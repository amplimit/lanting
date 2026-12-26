# Chat channels

**English** | [简体中文](../zh/channels.md)

## Channel adapters

Lanting ships a stable HTTP + WebSocket protocol at `/api/v1/channel` for external adapter daemons. Adapters run outside Lanting's trust zone and translate between chat platforms and Lanting's wire format. The ids an adapter sends (of senders, groups and threads) hold no `|` and no part between slashes that is `.` or `..`, which would be merged in a chat's address by a proxy that decodes `%2F`: the gateway drops a message with one.

| Adapter | Repository | Status |
|---------|-----------|--------|
| Telegram | [lanting-channel-telegram](https://github.com/amplimit/lanting-channel-telegram) | Available |
| Lark / Feishu | [lanting-channel-lark](https://github.com/amplimit/lanting-channel-lark) | Available |
| Discord | [lanting-channel-discord](https://github.com/amplimit/lanting-channel-discord) | Available (gateway 0.2.11 or later) |
| Slack | — | Planned |

From v0.2.13, `sudo lanting update` updates the adapters on the machine after the gateway, each from its own latest release (see [Upgrading](install.md#upgrading)).

The Lark / Feishu adapter takes Lark's events over Lark's long connection, which needs no public URL, or on an HTTP webhook (`im.message.receive_v1`). It answers private chats, and groups and their threads (topics): a mention of the bot in a group, a reply to one of its messages or a command is to it, and a thread is a conversation of its own (see [Group chats](#group-chats)). See its README for setup, the permissions groups need, and the message kinds it carries.

The Discord adapter answers private messages and server channels: a mention of the bot in a channel, or a reply to one of its messages, opens a thread, a conversation of its own, and a server can be let in as a whole or a channel at a time (see [Group chats](#group-chats)). See its README for the bot's setup.

Accounts (`[[channels.<channel>.accounts]]`) and `[[bindings]]` in config.toml apply without a restart: an account added can connect at once, and one dropped or given another `adapter_token_ref` has its adapter's session closed, so the adapter connects again and is let in or refused (see [Configuration](configuration.md)).

An agent can only send through the channel accounts that `[[bindings]]` binds to it. With an account's `dm_policy = "allowlist"` (the default) it can only message senders in `allow_from` or admitted with an invite code (below); with `dm_policy = "open"` it can message anyone the bot can reach on that platform, so use `open` only for bots meant to be public. With `dm_policy = "allowlist"`, it can message a group only while the group may use the bot (see [Group chats](#group-chats)); with `open`, any chat the bot can reach, groups included.

**Admitted or connected.** These are two different things, and the owner needs the second for their own account:

- *Admitted* (`allow_from`, an invite code, or anyone on an `open` account): the bot answers the sender. Lanting takes them for someone other than the agent's owner, whoever they are.
- *Connected* (linked to a Lanting account; see "Connecting a chat account"): the bot answers them as that Lanting user, and as the agent's owner when they own it.

An owner whose own chat-app account is only admitted is treated as someone else there: the agent's shell, file and memory tools wait for their approval, which they can give only in the web chat (see [Tools in other people's conversations](chats.md#tools-in-other-peoples-conversations)); nothing they say there changes the agent's memory; the admin commands (`/model`, ...) need `admins`, and even then the calls that wait for the owner (shell, files, memory, MCP) are approved only from the web chat; and those chats are not searched with their others nor listed in the web chat. So connect your own account from the agent's settings page (**chat apps** > **connect**), even when the bot already answers it: open the link shown, or send the bot `/start <code>` (a bare code connects only an account the bot does not answer yet; one it answers passes it on to the agent). It stays admitted as before. The **chat apps** section lists connected accounts only. `lanting access list` shows the senders let in by `allow_from` or an invite, with `linked="<name>"` beside those connected (an `open` account's senders are not listed).

<a id="chat-apps-from-the-dashboard"></a>
## Chat apps kept by the gateway

Besides the accounts in config.toml, the gateway keeps chat apps that the operator connects through the management API (`/settings/chat-apps`, operator only; the dashboard page for it comes later), in its database. Both run side by side, and a change to either applies at once, without a restart: config.toml read again keeps the chat apps, and a chat app changed keeps config.toml's accounts.

- **config.toml wins.** An account config.toml has is config.toml's. A chat app the gateway keeps under the same channel and id is listed with `shadowed: true` and does not run while config.toml has the account. Of config.toml's account, only `dm_policy` and `group_policy` change through this API, written to config.toml as the agent's page writes them (see [Who can reach a bot](#who-can-reach-a-bot)); the rest is changed in config.toml. A `[[bindings]]` entry for a chat app's account wins over the agent the chat app names.
- **What a chat app is.** A `telegram`, `lark` (Lark or Feishu, over the long connection only) or `discord` account; an id of 1 to 64 lowercase letters, digits, `-` and `_`; the agent it is bound to; the policies a config.toml account has (`dm_policy`, `allow_from`, `group_policy`, `allow_groups`, `admins`, `bot_username`); and the platform's settings that are not secret (Lark: `app_id`, and `domain`, `lark` or `feishu`). The agent's page sets its policies as it does for config.toml's accounts, in the database.
- **Its adapter token.** The gateway makes it and keeps it as the credential `channel:<kind>` / `<id>` (encrypted with `LANTING_AGE_KEY`, without which no chat app is made), so the adapter connects as config.toml's do. It is shown only when asked for, with `?show_token=true` on the request that makes it or on `POST .../token`, and only where the gateway does not run the chat app's adapter: where it does, it gives the token to the adapter it starts and shows it to no one (409; see [Adapters the gateway runs](#adapters-the-gateway-runs)). A new one, made on request, ends the session the old one let in, and the old one is refused. It is not listed with the credentials (`GET /credentials`, `lanting credential list`), and cannot be disabled, removed or made anew there: only on the chat app's page, by the operator. While config.toml has an account of the same id, or one of its accounts connects with that credential, it is config.toml's token: it is listed with the credentials and changed there, as any other.
- **The platform's secrets** (Telegram's and Discord's `bot_token`, Lark's `app_secret`) are set one at a time and kept encrypted as `channel-app:<kind>` / `<id>.<field>`. No answer gives one back, only whether each is `set` or `missing`; they are not listed with the credentials (`GET /credentials`, `lanting credential list`), cannot be made or changed there, and never let an adapter in. The gateway sends them, with the settings, to the chat app's adapter in managed mode: only to the instance the gateway runs, where it runs it, and otherwise only over loopback or TLS (see [Managed adapters](#managed-adapters)). Until the adapters take their settings from the gateway (later steps of #519), run the adapter with its own config file and the adapter token, asked for with `show_token=true` where the gateway does not run it.
- **A policy this version does not know**, written by a later one, keeps a chat app from running; it is listed with `unknown_policy: true` and `read_only: true`, and can only be removed.
- **Paused**, a chat app is not run: its adapter's session is closed and it is refused, and its messages are not routed, until it is resumed. Removed, its adapter token and secrets go too, and so does who it let in (by invite or as a group) and what was noted on it (senders turned away, their earlier ids, the threads of its groups): a chat app made again under that id, for another bot or agent, starts with none of it, and one made where something was left behind clears it first. A token one of config.toml's accounts uses stays, and so does who config.toml's account of that id let in.

| Request | Does |
|---------|------|
| `GET /settings/chat-apps` | the kinds a chat app can be, with their settings and secrets; config.toml's accounts (`source: "config"`, `read_only: true`) and the chat apps (`source: "dashboard"`), each with whether an adapter is connected (`connected`), its secrets `set` or `missing`, `revision`, `paused`, `last_error` and `last_error_at`; of the adapter connected, whether it is `managed`, what it last said of its platform (`adapter_state`), and why it is not sent the secrets (`secrets_withheld`); of each chat app, `unit`: the systemd unit the gateway runs its adapter as (`unit`), whether it `runs` it, `active_state`, `sub_state` and `restarts` as systemd says, the command that shows its log (`logs`), what systemctl said when it last failed to start or stop it (`error`), and why it is not run, with what to do (`cannot_run`: `reason`, `says`, `run`) |
| `POST /settings/chat-apps` | make a chat app: `channel`, `account_id`, and `agent_id`, the policies and `settings` as wanted; answers `{"chat_app"}` (201), with `"adapter_token"` too given `?show_token=true`; 409 when config.toml has the account or the chat app is there already, and for `show_token=true` where the gateway runs the adapter |
| `GET /settings/chat-apps/{channel}/{id}` | one: config.toml's account when it has it, else the chat app |
| `PATCH /settings/chat-apps/{channel}/{id}` | change what is given; `settings` replaces them all, `null` clears `agent_id` or `bot_username`, and `revision`, given, refuses a change made from an older read (409) |
| `POST .../pause`, `POST .../resume` | stop or start running it |
| `PUT .../secrets/{field}` | `{"value": "..."}`, replacing what was set; answers `{"field", "state": "set", "revision"}` |
| `POST .../token` | a new adapter token: answers `{"chat_app"}`, with `"adapter_token"` given `?show_token=true` (409 where the gateway runs the adapter, which it restarts with the new one) |
| `DELETE /settings/chat-apps/{channel}/{id}` | remove it (204) |

Each change is audited: `chat_app.created`, `chat_app.updated` (with the names of the fields changed), `chat_app.paused`, `chat_app.resumed`, `chat_app.secret.set` (with the field), `chat_app.token.regenerated` and `chat_app.deleted`; config.toml's policies as `channel_account.policy.changed`. No secret is ever in one. With `trust_header` on, nobody is the operator: the chat apps already in the database keep running as they are, but nobody can manage them from the dashboard until `trust_header` is off.

<a id="adapters-the-gateway-runs"></a>
### Adapters the gateway runs

A gateway that runs as root and as the main process of the systemd unit `lanting` (as install.sh sets it up) runs the adapter of each chat app it keeps itself: one process for each chat app, as an instance of a systemd template unit, `lanting-channel-<kind>@<id>.service`, with the id escaped as `systemd-escape` writes it (a `-` becomes `\x2d`: `lanting-channel-lark@eu\x2dsales.service`). Each runs as a user of its own (`DynamicUser=yes`), with the system read-only, no home directories and no privileges, and keeps what it needs between runs in `/var/lib/lanting-channel-<kind>/<id>`.

- **Installed by root, on the command line.** The template unit, `lanting-channel-<kind>@.service`, and the adapter's binary, `/usr/local/bin/lanting-channel-<kind>`, are installed with `sudo lanting channel install <kind>` (see [Installing an adapter](#installing-an-adapter); the template is `contrib/systemd/lanting-channel@.service`). The gateway installs nothing. Until a kind is installed its chat apps are not run, and each says so: `unit.cannot_run.reason` is `not_installed`, with the command to run in `unit.cannot_run.run`. A binary that is not there, or is not root's alone to change (it or its directory writable by others), is not run either (`no_binary`, `binary_unsafe`), and the instances the gateway runs of that kind are stopped: systemd would run what was put there. Each chat app whose instance is stopped so is given a new adapter token (audited as `chat_app.token.regenerated` with `"by": "gateway"`), as what ran as it could have kept the one it had; and until the binary is mended nothing gets in for that kind's chat apps, over the socket or over TCP (403). Once a kind is installed, the gateway starts its chat apps' adapters within a minute, or at the next change.
- **What it starts, restarts and stops.** At start-up, whenever the chat apps change, and every minute, the gateway starts the adapter of each chat app that is not paused, not `shadowed` by config.toml and of a policy it knows; restarts it when what it is given changes (a new adapter token); and stops it when the chat app is paused, removed or shadowed. One that should run but does not (stopped by hand, failed) is started again at the next look: pause the chat app to stop its adapter. systemd restarts an adapter that exits (`Restart=always`): an adapter that cannot apply new `settings` in place exits, and is sent them as its new session opens. The instances are not stopped with the gateway: while it is down, each adapter that exits (as it cannot connect) is started again every few seconds (`RestartSec=5`, without a limit), and the gateway starts any stopped as it comes back. To stop them all with Lanting: `sudo systemctl stop lanting 'lanting-channel-*@*'`.
- **A new adapter token as it takes a chat app on.** Each time the gateway writes an instance's file anew (it runs the chat app's adapter for the first time, after a pause, after a reboot), it first gives the chat app a new adapter token (audited as `chat_app.token.regenerated` with `"by": "gateway"`), so a token shown or used before no longer lets anything in. If the file cannot be written (`/run` full, say), the token made for it is kept and given at the next try, which waits 5 seconds after the first failure and twice as long after each next one, up to 5 minutes; the chat app's `unit.error` says why meanwhile.
- **Only its own units.** An instance is the gateway's when the gateway wrote its file (below). It never starts, restarts or stops any other: an instance of a chat app's unit that runs without that file, started by someone else, is left alone and said so (`cannot_run.reason` is `foreign`, with the `systemctl stop` that lets the gateway run it), and no unit of config.toml's accounts is touched (their adapters keep their own units and config files).
- **What it writes.** `/run/lanting/channels/<kind>/<id>.env`: root's, mode 0600, in a directory only root reads; systemd reads it as root before it starts the adapter as its own user. It holds `LANTING_MANAGED=1`, `LANTING_CHANNEL_ID`, `LANTING_ACCOUNT_ID`, `LANTING_GATEWAY_SOCKET` (`/run/lanting/channel.sock`), `LANTING_GATEWAY` (the gateway's `listen` as a `ws://` URL, on loopback when `listen` is a wildcard) and `LANTING_ADAPTER_TOKEN`, and is removed when the instance is stopped. No platform secret is in it: those go to the adapter over the socket. `/run` is emptied at boot; the gateway writes the files again as it starts.
- **The socket, and only the instance.** The gateway listens on `/run/lanting/channel.sock` for the channel protocol as on `listen` (`/api/v1/channel` and `/api/v1/channel/files`). Anyone on the host may connect to it, but for a chat app whose adapter the gateway runs, only that instance gets in, managed or not, on every route: a connection for it over TCP, or over the socket from any other process (root's included), is refused with 403, so nothing else can take the account from it, read its chats or send as it. That holds from the gateway's start, before it has looked at the units, and while the kind's binary is gone or not root's alone (then nothing gets in at all); it stops holding only when the gateway finds the kind not installed or the instance started by someone else. When systemd does not say how the instance is as a connection is checked, the connection is turned away for now with 503, not refused, and the gateway logs it at most once a minute. How the gateway tells the instance is under [Managed adapters](#managed-adapters).
- **Logs.** `journalctl -u 'lanting-channel-<kind>@<id>.service'` (the chat app's `unit.logs` gives the command), and `systemctl status` of the same unit. What the gateway starts, restarts and stops is in its own log (`journalctl -u lanting`).
- **Where it runs none.** A gateway that does not run as root, or not as the unit `lanting`, starts no adapter, and its chat apps say so (`not_root`, `not_systemd_unit`). Run the adapter yourself in managed mode, with the environment above (without `LANTING_GATEWAY_SOCKET`) and the adapter token, asked for with `POST .../token?show_token=true`.

<a id="installing-an-adapter"></a>
### Installing an adapter

What the gateway runs with a chat app's secrets is installed by root on the server, not from the dashboard, so that whoever installs it is someone who can look at what it is first. `telegram`, `lark` and `discord` are the kinds:

```bash
sudo lanting channel install telegram            # its latest release
sudo lanting channel install lark --version v0.4.0
sudo lanting channel install discord --file ./lanting-channel-discord-x86_64-unknown-linux-musl.tar.gz
sudo lanting channel update telegram             # a newer release, if there is one
sudo lanting channel remove telegram
```

- **What it takes.** A release of `amplimit/lanting-channel-<kind>`: `lanting-channel-<kind>-<arch>-unknown-linux-musl.tar.gz` for this machine, with its `.sha256` and its minisign `.minisig`; or, with `--file`, such an archive you bring, with those beside it if it has them. The archive must match its checksum, and its signature is verified with a key Lanting ships, as for [packs](packs.md#installing-a-pack). One that does not verify, or has no signature, is installed only with `--unsigned-ok`: a file, or an official release only while Lanting ships no release key (the adapters' releases are signed with minisign from managed mode on, but this Lanting ships no key yet: from the release that ships it on, an official release that does not verify is refused, `--unsigned-ok` or not); never over a version that verified. One whose signature is by a key Lanting trusts but does not verify is never installed. The release's notes may say the Lanting it needs (`Requires Lanting >= X.Y.Z`, read as `lanting update` reads them); one that needs a newer one is refused. Its binary must run here and say, as `nobody`, `lanting-channel-<kind> <version>` with the release's version (`--version`), and that it runs in managed mode: `--capabilities` must exit 0 and print a JSON object whose `managed` is `1` (`{"managed":1}`). An adapter older than managed mode fails `--capabilities`; it would be started by the gateway and never get its settings, so it is refused, with what to do.
- **What it does.** It says what it installs (version, where from, checksum, whether the signature verified, what it restarts) and asks; `--yes` agrees. Then it puts the binary in place as `/usr/local/bin/lanting-channel-<kind>` (root's, mode 0755, in one rename; the one there before kept as `lanting-channel-<kind>.old`), writes the template unit Lanting ships (built into `lanting`, so it comes with Lanting's release and from nowhere else) as `/usr/local/lib/systemd/system/lanting-channel-<kind>@.service`, has systemd read it (`systemctl daemon-reload`), and records what it installed in `/etc/lanting/channels/<kind>.toml` (version, release or file, the archive's sha256, the signature). The gateway starts the adapters of that kind's chat apps within a minute. Put local changes to the template in a drop-in (`systemctl edit lanting-channel-<kind>@`): it is written over when it changes.
- **What it restarts.** `update` installs the latest release only when it is newer than the one installed (with `--version` or `--file`, the one named); when nothing is newer it brings the template up to date with the one this Lanting ships. Each unit that runs the binary and is active is then restarted and watched, as `lanting update` watches an adapter: the gateway's instances of the kind (those whose file is in `/run/lanting/channels/<kind>/`), and the units of config.toml's accounts that run the same binary, as `lanting update` finds them; never an instance someone else started. One that is starting (as systemd starts an adapter again after it exits) is not restarted: it starts on the new binary. While the gateway's unit is not active, its instances are not restarted either: they cannot run without it, and each starts on the new binary as it starts again. An instance that exits with status 75, as a managed adapter does to be started again, or that the gateway restarts while it is watched, is watched on its next run, up to twice. One that does not stay up on the new binary is given back the binary and the template there were, and restarted on them.
- **Removing.** `remove` is refused while a chat app of that kind that is not paused is in the gateway's database (it names them: pause or delete them first), while the gateway still runs an instance of it, or while another unit (config.toml's accounts') runs its binary. Then it removes the template, has systemd read the units again, and removes the binary, the one kept before it and the record. Paused chat apps of that kind stay; resumed, they say the adapter is not installed.
- **With `lanting update`.** `sudo lanting update` updates each kind installed so, after the gateway, by the same steps, from the kind's latest release (see [Upgrading](install.md#upgrading)); it takes no `--unsigned-ok`, so an official release that does not verify is installed only over one installed with `--unsigned-ok`, and only while Lanting ships no release key (the table says so); one installed from a file is left to `lanting channel update --file`. When it has put a new release of Lanting in place, the new `lanting` brings the templates up to date.
- **One at a time.** `lanting channel` holds the lock `lanting update` holds (`.lanting-update.flock` beside the binaries), as both replace the adapters' binaries; a run turned away says which command holds it.

<a id="managed-adapters"></a>
### Managed adapters

An adapter in managed mode keeps no config file of its own: the gateway sends it the chat app's settings and secrets over the channel WebSocket, and it tells the gateway how its side of the platform is doing. This is for adapter authors; an adapter that does not ask for it works as before and is sent nothing new. Managed mode is only for chat apps the gateway keeps: config.toml's accounts keep their adapters' own config files, and an upgrade asking for managed mode for one is refused with 409.

**The upgrade.** `GET /api/v1/channel?channel=<kind>&account=<id>&managed=true`, with `X-Adapter-Token`, as any adapter connects (`since` and `writing=true` may be given too).

**Started by the gateway**, an adapter takes no arguments: it runs in managed mode when `LANTING_MANAGED=1`, reads its channel, account and adapter token from `LANTING_CHANNEL_ID`, `LANTING_ACCOUNT_ID` and `LANTING_ADAPTER_TOKEN`, and connects over the Unix socket `LANTING_GATEWAY_SOCKET` (the same HTTP upgrade, with any `Host`; its files go to `/api/v1/channel/files` over it too). `LANTING_GATEWAY` is the gateway's TCP address, over which an adapter the gateway runs is refused (403). It keeps what it needs between runs in `STATE_DIRECTORY`, which systemd sets.

**What the gateway sends, in order:**

1. `commands`, as to every adapter.
2. `settings`, at once:

   ```json
   {"kind": "settings", "account_id": "sales", "revision": 7,
    "settings": {"app_id": "cli_a1", "domain": "feishu"},
    "secrets": {"app_secret": "..."}}
   ```

   `settings` holds the platform's fields that are not secret, `secrets` those of its secrets that are set (Telegram and Discord: `bot_token`; Lark: `app_secret`), by field. `revision` is the chat app's revision they were read at: each `settings` sent after has a greater one, though not by one. When the secrets are not sent, `secrets` is left out and `withheld` says why (see below).
3. What any adapter is sent: the replay after `since`, replies, `writing` when asked for.

`settings` is sent again whenever the chat app's settings or one of its secrets change, in the same session, and not for a change of who may use the bot. The adapter then starts its side of the platform again with what it was sent, and keeps its WebSocket: a secret changed does not end the session, as the adapter token is the same (a new adapter token does end it). An adapter runs with the last `settings` it was sent, and may skip one whose `revision` is not greater than the one it runs with. `settings` is neither numbered nor replayed: each session is sent the settings as it opens. A session whose secrets are withheld is not sent `settings` again when only a secret changes, as what it is sent stays the same.

**What the adapter sends:** `status`, whenever its side of the platform changes:

```json
{"kind": "status", "account_id": "sales", "state": "auth_failed",
 "error": "Lark refused the app's id or secret", "revision": 7}
```

`state` is `connecting`, `connected`, `auth_failed` (the platform refused what it was sent) or `failed` (anything else that keeps it from the platform: a setting or secret missing, the platform not reachable); `error`, for the last two, says what went wrong as the operator should read it. `error` must never hold a secret, nor a token the adapter got with one (a Lark tenant access token, a bearer token): the gateway removes what it can recognize, but cannot know every token a platform hands out. `revision` is that of the `settings` the adapter runs with: a `status` whose `revision` is lower than that of the last `settings` the gateway sent the session is about settings it no longer has, and is dropped, so an adapter still applying older settings cannot overwrite what is shown for the newer ones; send it on every `status`. `auth_failed` and `failed` are kept as the chat app's `last_error` (`<state>: <error>`, on one line, at most 500 characters), with `last_error_at`; `connected` clears them; `connecting` changes neither. Of `error`, the gateway reads the first 4 KiB, and replaces with `[secret]` any of the chat app's secrets, its adapter token and every secret sent to the session before, as they are, percent-encoded or in base64, alone or within more (as in `id:secret`); what looks like a bearer token, Basic credentials, a Telegram bot token or a Lark tenant access token; and the start of a secret, of 8 characters or more, that the error ends with, as an error cut short does. A `status` that says what the last one said is dropped before anything is read, and `last_error` is written at most once a second: one that comes sooner is written when the second has passed, the last of them only, though the adapter disconnected or connected again by then. The adapter connected's last state is shown as `adapter_state`. A `status` is taken from an adapter that does not run in managed mode too; an older gateway drops one as a frame it does not know.

**Secrets only to the adapter's instance, or over loopback or TLS.**

- **Where the gateway runs the adapter**, only its instance connects at all (see [Adapters the gateway runs](#adapters-the-gateway-runs)), so only it is sent the secrets. The gateway tells it by the connection over its socket: the kernel says which process connected (`SO_PEERCRED`, and a pidfd of that process with `SO_PEERPIDFD` on Linux 6.5 or later), and that process must be in the cgroup systemd runs `lanting-channel-<kind>@<id>.service` in (or one below it; the cgroup is the one systemd said at the gateway's last look, and systemd is asked again, for at most 5 seconds, only when the process is not in that one) and still be of the user that connected, the kind's binary must still be root's alone, and, with a pidfd, the process must still be there once its `/proc` was read, so what was read is its own and not another's given its process id since. Over TCP it is refused: a forwarder on this host could make the network look like loopback (below).

Otherwise (the gateway does not run the adapter: it is not root or not the unit `lanting`, or the kind is not installed), the gateway, which serves plain HTTP, sends the secrets over TCP only when no one between the adapter and it could read them:

- the connection comes from this host's loopback (`127.0.0.0/8`, `::1`) and no proxy passed it on (none of `Forwarded`, `X-Forwarded-For`, `X-Forwarded-Host`, `X-Forwarded-Proto`, `X-Real-IP`); or
- a proxy the gateway trusts passed it on, and its `X-Forwarded-Proto` says `https` (or `wss`) for every hop. The proxies trusted are those that may name the client: `trust_header.allowed_proxies` with `trust_header` on, this host's loopback otherwise. Put the adapter behind a proxy that terminates TLS on the gateway's host, or run it on the gateway's host. The proxy must set `X-Forwarded-Proto` itself, overwriting any the request came with, never pass it on: nginx with `proxy_set_header X-Forwarded-Proto $scheme;` (as the examples in [Deploy](deploy.md) and [Accounts](accounts.md#accounts) do); Caddy's `reverse_proxy` sets it itself. An nginx without that line passes on whatever the client, or a CDN before it, wrote: a CDN that reaches the origin over plain HTTP but writes `https` would have the secrets sent in the clear.

Otherwise `settings` is sent without the secrets and with `withheld`, why; the gateway logs it, keeps it as the chat app's `last_error` (`secrets withheld: ...`), and shows it as `secrets_withheld` while that adapter is connected. A gateway without `LANTING_AGE_KEY` withholds them too. No secret is written to the gateway's log or the audit log, or given back by the API.

**A forwarder on this host makes the network look like loopback.** A connection that reaches the gateway from loopback, without forwarding headers, is taken as made on this host. Anything on the host that relays TCP connections from the network to the gateway's port without adding those headers (an nginx `stream` block, `socat`, an LXD proxy device, `ssh -R` with `GatewayPorts`) makes a plain connection from anywhere look like one from loopback, and the secrets are sent over it in the clear. Do not run such a forwarder to the gateway's port; reach the gateway from elsewhere only through an HTTP proxy that terminates TLS and sets the headers above. This holds only of adapters the gateway does not run: those it runs get their secrets over its socket alone.

## Chat commands

A message that is only a command is answered by the gateway or the agent and never reaches the model, in a channel conversation and in the dashboard chat (where typing `/` lists them). `/name@botname` works too; an unknown command, or a command given words it does not take, gets a short answer saying so.

| Command | Does |
|---------|------|
| `/new` (`/reset`, `/clear`) | starts a new chat; the earlier one is kept |
| `/stop` | stops the reply being written |
| `/retry` | answers the last message again |
| `/undo` | takes back the last message and its reply; they stay stored as a version |
| `/status` | the agent, the chat's model and thinking, its title and length, replies waiting |
| `/model [name\|number\|default]` | lists the models the agent may use, or sets this chat's own; `/new` goes back to the agent's |
| `/think [off\|on\|level\|tokens\|default]` | shows or sets how much this chat's model thinks, within what its `thinking` offers |
| `/agent_model [name\|number\|default]` | sets the agent's model, as its settings page does, for every chat without one of its own |
| `/usage [days]` | the agent's model calls and tokens, per model (30 days by default) |
| `/approve [always] [id]`, `/deny [id]` | answer the step of this conversation waiting for approval: the one named by its request id, else the one that waited longest |
| `/allow <sender>`, `/allow group <id>` | the agent's owner, in their connected chat with the bot, lets in someone, or a group, the bot turned away (see [Who can reach a bot](#who-can-reach-a-bot)) |
| `/disconnect` | in a chat app, ends this account's link to a Lanting account (see [Connecting a chat account](#connecting-a-chat-account)) |
| `/whoami` | who the gateway takes you for, and whether you may use the admin commands |
| `/help` (`/commands`) | lists them |

`/model`, `/think`, `/agent_model`, `/usage`, `/approve` and `/deny` spend the agent owner's credentials or let a step through, so only admins may use them: in the dashboard, the agent's owner; in a channel, the agent's owner once they connected that chat account to their Lanting account (see [Connecting a chat account](#connecting-a-chat-account)), and the senders listed in the account's `admins` (none by default):

```toml
[[channels.telegram.accounts]]
id = "acme-bot"
allow_from = ["tg:123456789", "tg:987654321"]
admins = ["tg:123456789"]
```

In a chat app whose adapter shows buttons (Telegram, Discord), the message saying a step waits for approval carries **Approve**, **Approve for this chat** and **Deny** when the person in that chat may decide: a press sends `/approve <id>`, `/approve always <id>` or `/deny <id>` for that request, as if typed, with the same checks; the bot takes the buttons off the message once one is pressed. A request decided meanwhile (in the web chat, or by another press) answers that it was already decided. Adapters without buttons show the text, which says how to answer by command.

A Telegram adapter that knows the command list sets it as the bot's command menu (`setMyCommands`) when it connects, so typing `/` in Telegram shows them. The Discord adapter sets them as the bot's slash commands, with a `text` option for those that take something after their name.

## Invite codes

Instead of adding every team member to `allow_from`, an operator can hand out one-time invite codes for an `allowlist` account:

```sh
lanting invite create --channel telegram --account acme-bot           # expires in 24h
lanting invite create --channel telegram --account acme-bot --expires 2h
```

The command prints a code such as `7K3M-QX9P-2HWD-RT4B` once. Send it to the person over a channel you trust (the way you hand out the code is what vouches for them). They message the code to the bot in a private chat, or open `https://t.me/<bot>?start=<code>`, which sends `/start <code>`; case, dashes and spaces don't matter. The gateway then adds their sender id to the account's allowlist, marks the code used, records a `channel_access.granted` audit entry and replies with a short welcome. The code itself is not passed to the agent. Their later messages reach the agent like those of anyone in `allow_from`.

- A code works once, only for the channel and account it was created for, and expires after `--expires` (default 24h, at most 30d). Lanting stores only its SHA-256 hash.
- A wrong, used, expired or revoked code gets the same answer ("That pairing code is not valid or has expired."), so a sender can't tell which. Each sender gets 5 attempts per account every 15 minutes; after that any code, a valid one too, is answered "Too many tries" until the 15 minutes are over. Failed attempts are logged.
- On `dm_policy = "open"` accounts everyone is already admitted, so codes are passed to the agent as ordinary messages.
- An invite code admits a sender; it does not connect them to a Lanting account. For the operator's or an agent owner's own chat-app account, use **chat apps** > **connect** instead (see "Connecting a chat account"), or as well, if it is already admitted.

A sender who is not paired yet is answered and never reaches the agent: `/start` gets a welcome that asks for the pairing code, `/help` explains how to pair, and any other message "Not paired yet. Send your pairing code, or /help." Every message is answered, at most 3 a minute per sender (and to at most 10,000 senders at once per account), so a stranger cannot make the bot send more. Commands are read in any case, with or without `@botname`. The texts can be set per account, for a bot that speaks another language; a text left out or blank keeps the default, and changes apply without a restart:

```toml
[channel_texts.telegram.acme-bot]
welcome      = "你好！使用前请先配对：发送你拿到的配对码。"
unpaired     = "还没有配对。请发送配对码，或发送 /help。"
invalid_code = "配对码无效或已过期。"
help         = "这个机器人只回复已配对的人。请发送管理员给你的配对码。"
paired       = "配对成功，现在可以聊天了。"
too_many_tries = "尝试次数太多，请几分钟后再发送配对码。"
```

A text is cut to 2000 characters, and the gateway warns about texts for an account it does not declare.

The agent's owner can do the same from its settings page (see [Who can reach a bot](#who-can-reach-a-bot)). The operator manages invites and admitted senders with the same direct-database commands as `lanting user` (no gateway restart needed):

```sh
lanting invite list [--channel telegram] [--account acme-bot]   # status of each invite; codes are never shown again
lanting invite revoke <invite-id>                               # an unused invite
lanting access list [--channel telegram] [--account acme-bot]   # allow_from entries and invited senders
lanting access revoke --channel telegram --account acme-bot tg:123456789
lanting access revoke --all --account acme-bot [--channel telegram]   # every invited sender of the account
```

`access revoke` applies to the sender's next message, and the agent can no longer message them either. Entries in `allow_from` can only be removed from the config file; `access revoke` warns when a sender it removed is still listed there.

Invited senders are stored per account and outlive config edits. If an account is removed or switched to `open`, its grants stop applying but are kept, and apply again if the account comes back as `allowlist`. The gateway warns about such grants at start-up and `access list` marks them; clear them with `lanting access revoke --all`.

## Group chats

A bot can be used in the groups of its platform (Telegram groups and supergroups, not broadcast channels; Discord servers' channels and their threads; Lark groups and their threads), set per account:

```toml
[[channels.telegram.accounts]]
id = "acme-bot"
group_policy = "allowlist"           # "off" (the default), "allowlist" or "open"
allow_groups = ["tg:-1001234567890"] # with "allowlist"
```

- `off`: group messages are not used. A group that addresses the bot is told the bot is not used in groups yet, is listed for the owner as turned away, and the owner is told in their connected chat that groups are off for the bot and where to turn them on (no button, as letting the group in would do nothing yet).
- `allowlist`: the groups in `allow_groups`, and those the agent's owner lets in (see "Who can reach a bot"), may use it. A group not let in that addresses the bot is told it is not let in yet, is listed for the owner as turned away, and the owner is told in their connected chat with an **Allow the group** button (`/allow group <id>`). Talk in such a group that does not address the bot is not kept.
- `open`: every group the bot is added to. The agent can send to a group it was used in while the account is `open`.

A group let in lets its members use the bot there, and only there: it does not admit them to private chats.

**One conversation per group.** Everyone in a group shares one conversation with its own chats (`/new` starts another for all of them; `/retry` works in private chats only, since the last message may be someone else's). The reply goes to the group as a reply to the message it answers. Each message the agent gets says who wrote it: the name the platform shows (in quotes) and their sender id, and "your owner" when it is the agent's owner's connected account. Lines that members write that read like one of these labels are quoted.

**Servers and threads.** A platform whose groups are part of a larger one (Discord: a channel of a server) says so, and the server can be let in as a whole: the owner's notice of a channel turned away offers **Allow the whole server** and **Allow this channel**, and `allow_groups` and `/allow group` take either id. A channel may use the bot while it or its server is let in; letting in a server lets in all of it, channels made later included, for everyone in it. A thread in a channel is a conversation of its own, with its own chats, and replies go to it; the answer to a channel not let in goes to the channel, unless the thread was let in before. The agent may send only to channels and threads it has seen, while they or their server may use the bot; a server is not a place to send to (the gateway refuses one it knows, and an adapter refuses any). The agent is told the server, channel and thread a message was written in.

**When it answers.** The agent answers a message that addresses the bot: one that names it (`@acme_bot`), replies to one of its messages, or is a command. Other messages are not answered. The gateway keeps the last 30 of them per group (500 characters each, in memory only) and gives them to the agent with the next message that addresses it, as what was said since it was last addressed.

**Telegram's privacy mode.** It is on by default, and it is fixed for each group when the bot is added to it. While it is, Telegram gives the bot in a group only service messages (members joining and leaving, pins, a new title), commands meant for it (`/help@acme_bot`, or `/help` when it was the last bot to write there), replies to its messages and to messages meant for it, and messages sent via it: a mention that is not a reply never reaches it. Turn it off with BotFather (`/setprivacy`, Disable), then remove the bot from each group and add it again, as only that applies the change to a group; a group already let in stays let in. A bot that is an administrator of the group sees every message either way. The adapter says, for each group, whether the bot sees every message there, where it knows: from the mode the bot had when it was added, from its being an administrator there, or from a message only such a bot gets. Where it does not, or the gateway does not know (as after a restart, until the group writes again), the group's welcome asks members to reply to the bot or send it a command such as `/help@acme_bot`, and names a mention only where it is known to reach the bot. Where it is known not to, the owner who lets the group in is told how to turn privacy mode off, and the agent's settings page marks the group among those let in (not those in `allow_groups`, which it lists as ids).

**What reaches the bot.** An adapter may say which messages to the bot reach it in a group: a mention of it, a reply to one of its messages, or a command. A Lark bot without the permission to read every group message gets only the messages that mention it. The group's welcome then names only those. The owner who lets the group in is told that only those reach the bot, and that its adapter's README says how to let it see every message. Where the adapter does not say, as the Telegram and Discord adapters do not, the texts are as above.

**Who is who.** Whether a message is the owner's is decided per message. What the agent says in a group the whole group reads, and other members' lines come into the owner's turn too, so the owner's connected account there is not treated as in a private chat. Their turn is given none of what memory holds privately: no private facts, no recent events, and no prompt to save what they say unasked (the public facts it has, as every chat does); what they ask the agent to save is saved private, with no suggestion to make it public, though a fact it only repeats keeps its visibility. The tools in the table under [Tools in other people's conversations](chats.md#tools-in-other-peoples-conversations) wait for them as for anyone there, asked in their own chat with the same bot and in the web chat, and the request says they asked in the group, where always allowing it allows it for everyone there (for a tool that runs things, that exact call only); what they ask the agent to save or forget is done without asking. What the reading tools and subagents gave is not kept in a reply's steps for later turns, and the group's summaries never save facts to memory. Everyone else is someone other than the owner (see [Tools in other people's conversations](chats.md#tools-in-other-peoples-conversations)): their calls wait for the owner, who is asked in their own chat with the same bot and in the web chat, never in the group; the group is told the agent is checking with its owner, and the owner is shown what that member wrote. "Always allow there" applies to the group. In the group itself, `/approve` and `/deny` need the step's id, so the owner decides only a step they saw. A group's chats are not the owner's own: they are not searched with the owner's chats, and a task scheduled there is not the owner's.

<a id="who-can-reach-a-bot"></a>
## Who can reach a bot

An agent's settings page manages its bots without the CLI (**who can reach the bot**, owner only; `GET /agents/{id}/channel-access`). For each account bound to the agent, it sets who may write to it in private chats (`dm_policy`: those let in, or anyone) and in groups (`group_policy`: off, those let in, or any group it is added to). A change to one of config.toml's accounts is written to its `[[channels.<channel>.accounts]]` table in config.toml, keeping the rest of the file (comments included); a change to a chat app the gateway keeps (see [Chat apps kept by the gateway](#chat-apps-from-the-dashboard)) is written to the database. Either applies at once, without a restart (`PUT .../channel-access/policy`, audited as `channel_account.policy.changed` with what it was). What it writes must load: if config.toml holds the account otherwise (an inline table), or has a hand edit the gateway could not load, the file is left as it is, nothing changes, and the page says why. Opening a bot to anyone asks first. With `trust_header` on, nobody sets them here: config.toml's accounts are changed in config.toml, and the chat apps the gateway keeps not at all until it is off. Turning groups on lets the owner be told again of the groups turned away while they were off; a group cannot be let in while they are off. It lists:

- the senders in `allow_from` (changed in config.toml only);
- the senders let in by an invite or connect code, or by the owner, and whether each is connected to a Lanting account (the owner's own is marked). **remove** takes their access back from their next message (`DELETE .../channel-access/senders`); the owner's own connected account stays let in while it is connected.
- the invite codes made for it. **make an invite code** (1 hour to 30 days) shows a code once, with a `t.me` link when the bot's username is known; an unused one can be revoked. Connect codes are their users' own and are not listed.
- the groups it may be used in: those in `allow_groups`, those let in by the owner (**remove**), and with `open` those it was used in (while groups are `off`, none is used, but those let in stay for when they are on). A server let in as a whole is marked as one, and a channel let in names its server and, a server's channel, is named as its adapter last called it, renamed since or not, whichever of it and its server was let in first;
- the senders and groups it turned away recently, a group by its title and a server's channel with its server, which **let in the whole server** lets in with every channel in it: who, about how many times (counted as often as they are answered, at most 3 a minute), when last, and the start of what they last said, with anything that reads as a pairing code left out. **let in** admits them (`POST .../channel-access/senders`), and **dismiss** forgets them. Each account keeps the 100 who wrote last, for 30 days. Someone let in otherwise (`allow_from`, a code, the owner's connected account) who sends a code that does not work is not listed.

A sender can also be let in by id.

When someone the bot turns away writes, and the agent's owner connected their own account on that channel, the owner is told in their chat with the same bot (Telegram delivers it only if they have started that bot): who wrote and what, as plain text, with an **Allow** button that sends `/allow <sender>`. They are told once a day per sender, and about at most 5 senders an hour per account. The setting on the same page turns this off (`config.notify_unpaired = false`). Only the agent's owner can use `/allow`; it lets the sender in to the bot the owner sends it to. It lets in only an id that bot has seen, turned away or let in: a group's or a server's as a group, with or without the word `group`, and a sender's as a sender (`/allow group` with a sender's id is refused). An id it has not seen is answered so, and nothing is let in; the turned away are kept for 30 days after they last wrote (the last 100 per bot), so for an older notice, have them write to the bot again.

A sender let in is told they can talk now. Letting in, removing and making or revoking a code are audited as `channel_access.granted` (with `"by": "owner"`), `channel_access.revoked`, `channel_invite.created` and `channel_invite.revoked`.

<a id="connecting-a-chat-account"></a>
## Connecting a chat account

A Lanting user can connect their own Telegram account (or another chat app's) to their Lanting account, without the operator. An agent's owner should connect the account they talk to its bot from: until then, the bot answers it as someone else's (see "Admitted or connected"). On an agent's settings page, **chat apps** > **connect** makes a pairing code for each channel account the agent is bound to; it works once, for 10 minutes. The person sends it to the bot, or opens the link shown beside it, which sends `/start <code>`. The gateway then admits the sender as an invite does, links the sender to the Lanting user who made the code, and replies "Connected to Lanting account <name>."

- A linked sender who owns the agent may use the admin commands (`/model`, `/approve`, ...) without being listed in `admins`; `admins` stays for people without a Lanting account.
- A linked sender may write to the bots of every agent of the same user without another code.
- A sender is one user's, and a user has one sender per channel: linking again replaces the earlier link, and the earlier sender loses what the user's codes gave it. A code for a sender linked to another user is refused ("already connected to another Lanting account"): the person sends `/disconnect` to the bot first, which ends the link whoever it is to (`lanting access unlink --channel telegram tg:123` does the same for the operator). A sender who can already write to the bot links with the link (`/start <code>`) too; a plain invite code sent that way is left for its person.
- Links are listed, and removed, under **chat apps** on any agent's settings page (`GET` and `DELETE /me/channel-links`). Disconnecting takes back the access the user's codes gave the sender; an admission they had otherwise (`allow_from`, an invite) stays.
- An account bound to several agents (`[[bindings]]`) sends its messages to the first; only that agent's owner can make codes for it.
- Links are per channel, so an adapter's sender ids must be the same person on every account of the channel, as Telegram's user ids are. On Lark a sender is its `union_id`, the same person in every custom app of the tenant (an earlier Lark adapter gave the per-app `open_id`). Each message names the id its sender went by before, and the gateway notes it for the account (audited as `channel_sender.alias_noted`) and keeps what it had under the old id: the old id's admission counts for the new one, both ways (the agent may write to either), so the old id's chats, scheduled tasks and replies on their way still reach the person; an old id in `allow_from` or `admins` still matches, and the gateway's log says to replace it. Only the link moves to the new id, as a user has one sender per channel, and only when the account the message came through knows the old id (it admitted or turned it away, or a code was used by it there): an account cannot take the link of another account's sender. An account keeps at most 4 earlier ids per sender, the newest and the one whose link moved. The account's adapter is trusted here: one whose token leaks could name such an id as an earlier id of an id it chooses, which would then be that person on every account of the channel (see [Security Model](security.md#security-model)). A link the new id has already stays, and the old one's goes. Either is audited as `channel_link.moved`, with the users of both when one was dropped. Once the link moved, the old id's chats are listed under **in chat apps** with the new id's. A gateway before 0.2.17 does not take the new ids, and the adapter sends it the old ones. Going back: an adapter that gives the old ids again finds their admissions and chats where they were, but a link that moved is under the new id, so connect again; a gateway before 0.2.17 cannot open the database this one migrated, so going back to one means the backup taken before the update (`lanting restore`), which has no new ids, while an adapter that keeps giving them (the Lark adapter does, once a gateway took them) comes to it with senders it does not know: its README says how to give the old ids again. `lanting access list` shows who each sender is linked to. Creating a code and linking and unlinking are audited as `channel_link.code_created`, `channel_link.created` and `channel_link.removed`.
- Codes made with `lanting invite create` keep working as before: they admit a sender and link them to no one.

**Chat-app chats in the web chat.** Once connected, a user's chats with an agent in that chat app are listed in the agent's web chat too, under **in chat apps**, marked with the app (`GET /agents/{id}/channel-chats`); only their own, never other people's chats with the agent. One opens read-only: its messages, and the versions `/retry` and `/undo` left, which can be switched as in a web chat. In place of the message box a line says the chat lives in the app and continues there, with **continue on the web** (`POST /agents/{id}/chats/{chat}/move`). That moves it for good: it becomes one of the user's web chats, the app's next message starts a new chat if it was the app's current one, scheduled tasks made in it deliver to the web chat from then on, and the bot says in the app that the chat moved. It is refused while a reply runs or waits in the chat, and happens in order with the app's messages, so none lands in the chat once it moved. The bot names an earlier chat that moved, so it is not taken for the current one. Moves are audited as `chat.moved_to_web`. The files an agent sent are listed and downloaded only for the user's own chats, web or linked, not the ones it sent other people in a chat app.

The link needs the bot's username on the account; without it the page shows only the code:

```toml
[[channels.telegram.accounts]]
id           = "acme-bot"
bot_username = "acme_bot"    # the Telegram bot's username, for https://t.me/acme_bot?start=<code>
```

The reply to a link can be set like the other texts, with `{name}` for the account's name: `linked = "已连接到兰亭账号 {name}。"` under `[channel_texts.<channel>.<account>]`.
