# Dashboard

**English** | [简体中文](../zh/dashboard.md)

The gateway serves the dashboard of its own release, with nothing else to
install or start: open `http://localhost:3000`, create an agent, and start
chatting. It is served on `dashboard_listen` in config.toml
(`"127.0.0.1:3000"` by default, `""` for none), with the management API under
`/api` and the web chat under `/ws` on the same origin.

It asks for no login until you turn it on: until then it opens to root and the
administrators of the gateway's host, and to the users you name (see
[Who is trusted on the gateway's host](security.md#local-users)), who can do
everything; any other user of the host gets 403. Without `trust_header` it answers only requests
addressed to `localhost`, `127.0.0.1` or `[::1]` (or to an origin listed in
`allowed_origins`), so a web page whose host name leads to 127.0.0.1 cannot
use it; the management API on `listen` checks the same. From another machine use an SSH tunnel
(`ssh -L 3000:127.0.0.1:3000 <server>`, signed in as root or as an administrator), or put a proxy in front and let
people sign in, [with accounts of Lanting's own](accounts.md#accounts) or
[with your single sign-on](accounts.md#multi-user-mode-behind-an-sso-proxy).

It is in English or 中文, as each user chooses at the foot of the sidebar,
kept with the user on the gateway (`PUT /me/language` with
`{"language": "zh"}`, `null` for the browser's) so it follows them to
another browser; until they choose, the browser's language decides. What the
gateway answers itself (an error, a refusal) stays as it says it. The
dashboard's language is apart from an agent's (`config.language`, see
[Language](chats.md#language)), which sets what Lanting writes for the agent.

Below the language, each user chooses the theme the same way: light, dark,
or as the system (`PUT /me/theme` with `{"theme": "dark"}`, `null` for the
system's), and until they choose, the system's decides.

A gateway built from source embeds the dashboard when it is built first
(`npm ci && npm run build` in `apps/dashboard`, with Node.js 22.13+;
install.sh does this when it finds npm); without it, the port says how. See
[apps/dashboard/README.md](../../apps/dashboard/README.md) for the development
server (`npm run dev`).

## Usage

The dashboard's **usage** page (`GET /usage?days=30`) shows what the caller's model calls used, for 7 days to a year: calls and tokens, and their cost in US dollars for the models whose `[[llm.models]]` entry has a `price` (see Configuration), in all and by day, agent and model. Days are whole UTC days. Each call is counted under the model asked for, as `[[llm.models]]` names it, and input tokens read from and written to a provider's prompt cache are priced apart; both are recorded from v0.2.9, so calls from before are counted under the name the provider answered with (often not a configured one, so unpriced) and their cache tokens at the input price. A call still running, or whose provider reported no usage, counts at what was reserved for it, its most, and the page says how many there are. Searches through a search backend (Brave, Tavily, Exa) are counted apart, not as model calls. Usage on a credential is kept when it is deleted, counted as made without one. Without `trust_header`, the gateway's operator (its first user, made when it first starts: you, on a single-user gateway; see [Accounts](accounts.md#accounts)) can look at any user's, or everyone's (`?user=<id>` or `?user=all`), with a total by user; with `trust_header`, everyone sees only their own. A team's admins keep the team's usage page.

## Metrics

Set `metrics_listen` in config.toml (for example `"127.0.0.1:9464"`; empty, the default, serves none) for the gateway to serve Prometheus metrics at `/metrics` there, in the text format, with no login: keep it on loopback or a network only your Prometheus reaches (the gateway warns when it is not loopback, but serves it, unlike `listen`). It must be a port of its own, and applies on `lanting gateway restart`; if the port is taken, the gateway says so and runs without metrics. The counters start at zero when the gateway starts:

- `lanting_build_info{version}`, `lanting_uptime_seconds`;
- `lanting_agents_connected` and `lanting_channel_adapters_connected`, now;
- `lanting_agents_memory_limit_bytes` and `lanting_agents_memory_bytes`, the memory cap of all agents together and what they use now (`memory.max` and `memory.current` of their parent cgroup; the cap is `+Inf` when there is none, see [Agents' memory](configuration.md#agents-memory)); not served when agents run without cgroups;
- `lanting_llm_calls_total{provider, model, outcome}`, the LLM calls made for agents, each call to a provider counted once whatever credentials it tried (a request the gateway sends again, shortened, counts again; so does each model `web_fetch` tries). Web search through OpenRouter is not counted here, and the gateway's own calls, such as checking a model, are not counted. `outcome` is `ok`, `no_credential`, `unavailable`, `upstream_error`, `transport_error`, `budget_exhausted` or `other_error`;
- `lanting_llm_tokens_total{provider, model, direction}`, the input (cache reads and writes included) and output tokens of the calls that answered;
- `lanting_channel_messages_total{channel, direction}`, the messages adapters passed in (all of them, those turned away too) and the replies written to adapters (each part of a reply sent in parts counts; one written again after an adapter reconnects counts once);
- `lanting_cron_runs_total{outcome}`, the runs of scheduled tasks: `success`, `failure` (also one that could not be sent to its agent, or whose output could not be kept), or `skipped` by their wake check.

A counter keeps at most 1000 models per provider, and 1000 channels; past that, a new one is counted as `__other__`.

## Browsing an agent's workspace

An agent's owner can browse the files in its workspace from the dashboard (the agent's **workspace** page): folders, text and images shown in place, any file downloaded. It is read-only, and off unless the gateway allows it:

```toml
[workspace]
browse = true   # default false
```

The dashboard's **settings** page turns it on or off and writes it to config.toml (with `trust_header` on, only the file can); it applies at once. With it on, every agent's page is there unless its owner turns it off on the agent's settings page (`PUT /agents/{id}/workspace/access`); with it off, no agent's is, and an agent's settings cannot turn it on. Only the owner can browse, and not from another site's page. Links in the workspace are listed with where they point and never followed; the agent's database and `.lanting` are never listed or sent (by name: a copy the agent makes elsewhere is shown like any file, as the agent can read them anyway); files over 50 MB are not sent; images are shown in place and everything else is sent as a download. Changes are audited as `workspace.browse.changed` and `agent.workspace_browse.changed`.

## Packs

The operator's **packs** page (`/packs`) shows the capability packs installed on the server, their settings, which are edited there, and the agents each is enabled for; an agent's settings page has a **packs** sheet, where the operator enables and disables them for that agent, seeing first what will change. Packs are installed, updated and removed on the server with `sudo lanting pack`, never from the dashboard: the page gives the commands. See [On the dashboard](packs.md#on-the-dashboard).

## Chat apps

The operator's **chat apps** page (`/chat-apps`) connects the Telegram, Lark / Feishu and Discord bots agents answer in: add one with its credentials, pick its agent and who may write to it, and the gateway runs its adapter. Secrets are typed once and never shown again, only replaced. Adapters are installed on the server with `sudo lanting channel install <kind>`, never from the dashboard: the page gives the command where one is missing. See [On the dashboard](channels.md#chat-apps-on-the-dashboard).

## Updating and backing up

The gateway's operator can update Lanting and back it up from the dashboard, under **update** and **backups** on the settings page; nobody else sees them. `update_from_dashboard = false` in config.toml turns that off, and `backups_kept` (5 by default) says how many backups are kept; both apply at once, without a restart. The dashboard shows the setting but cannot change it.

**Update** shows the version that runs, when the gateway last looked for a newer release, and **check now** to look again (a look asked for within two minutes of the last shows what that one found). When a newer release is out, its release notes can be opened (rendered as Markdown, without raw HTML, with a link to the release on GitHub), and the components table says what would become of each component: a pack is updated by running its own `setup.sh` on the server. **Back up and update** asks once, without a password: it says the release, that the gateway and every agent restart and chats under way are cut off, where the backup goes and how much room there is, and which older backups are then removed; tick the box to go ahead. The page then follows the run step by step, with its latest output; while the gateway restarts it does not answer for a while, and the page keeps asking for up to 15 minutes. When it ends, the page says how: updated (reload the page for the new dashboard), rolled back, failed or interrupted, with the error and the backup made before it. Where the run got as far as installing, the commands to restore that backup are there too, folded, after when they are needed: only if the gateway does not start, or the release put back does not work because the new one had migrated its databases; restoring loses every chat, memory and file since the backup. A run that ended over a day ago is shown in a line, to open; `journalctl -u lanting-update` on the server has the whole output. Where the dashboard cannot start an update, the button is disabled with the reason (below); with `update_from_dashboard = false`, the page says to run `sudo lanting update` on the server.

**Backups** lists the backups with their time, size, what made them (before an update to a release, a backup on its own, or one from before notes), their full path to copy, what is missing from an incomplete one, and how to restore each: the commands to run on the server, one a line, each to copy. **Back up now** makes one while everything keeps running, after asking once. Backups cannot be downloaded from the page.

Who the operator is decides who can start one. Without a login on a single-user gateway, root, the server's administrators (the groups `sudo` and `wheel`) and the users in `[local_access]` are the operator on loopback (see [Who is trusted on the gateway's host](security.md#local-users)), and a request without an `Origin` header (`curl` to `listen`, say) is not another site's page: so with `update_from_dashboard` on, as it is by default, **they can start a backup, or an update to Lanting's latest official release**; no other user of the server can. With `trust_header` (single sign-on) nobody is the operator, so none of this is available: update on the server.

An update from the dashboard is `sudo lanting update` run for you: it backs up first (always, to the `HOME` of the gateway's service), installs the release, restarts the gateway, then updates the channel adapters (see [Upgrading](install.md#upgrading)). The gateway starts it with `systemd-run` as the transient unit `lanting-update`, outside its own service, which the update restarts, passing on the proxy it uses itself (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY`, in capitals or not) through a file only root reads (`update/env` in its data directory, which is made root's alone, 0700, and never followed through a link), so that a password in a proxy address is not on the command line or in what `systemctl show` tells anyone; the gateway removes that file once the run's unit is seen up (systemd reads the file before it starts the run's process) or the run has written its state, or once it did not begin or ended, but never while a start of `lanting-update` is queued and its process not yet started, nor while systemd cannot say. Its output is in the journal (`journalctl -u lanting-update`). Only one runs at a time: none starts while `lanting-update` is there (loaded, or with a job queued) or a `lanting update` on the server holds its lock, nor while systemd cannot say how `lanting-update` is or that lock cannot be read (503), nor while the gateway does not know yet whether the last run it started began (409, for at most 30 seconds). A unit left loaded once it ended (inactive or failed, with no job) for 30 seconds, because something still refers to it, is taken for gone. The release installed is the newest the gateway found when it last looked, which must be the one the page showed and newer than the gateway: no older release, and not the same one again. Where it is downloaded from is for `lanting update` to say, not the page. The operator confirms once, seeing the release, that agents restart and where the backup goes; no password is asked again.

The dashboard can start a run only where all of these hold; otherwise it says why, as one of these reasons:

| Reason | What is missing |
|---|---|
| `disabled` | `update_from_dashboard = false` |
| `not_root` | the gateway runs as root |
| `not_systemd_unit` | the gateway is the main process of the systemd unit `lanting` |
| `no_systemd_run` | `systemd-run` is on the server |
| `old_systemd` | systemd is 236 or newer |
| `no_cli` | `lanting` is beside the gateway's binary |
| `cli_unsafe` | that `lanting` and its directory are root's, and no one else can write to them; its path holds no white space, quotes, backslash, control characters, `=`, `$` or `%` |
| `no_release_for_arch` | Lanting publishes a release for this machine (x86_64 or aarch64) |

The gateway looks for a newer release once a day (`update_check = false` turns that off), and when the operator asks; a look asked for within two minutes of the last (the daily one included) is answered with what that found (GitHub answers 60 calls an hour from an address that does not sign in). With `update_check = false`, a look the operator asks for still fills `newer_release` in `/auth/info`, as the daily look would. Asked for, the gateway also checks what would become of each component, with `lanting update --check --json` (up to 90 seconds): in the background, so the answer does not wait for it (`components_pending: true` until it is done; ask `GET /settings/update` again), and not again within two minutes of the last. While `update_from_dashboard = false` the components are not checked at all, and the answer says so.

How a run goes is read from the state `lanting` writes (`update/state.json` in the gateway's data directory); the gateway writes none of it. A run that says it runs, while nothing of it does (its unit, its lock, its process) and its state has not changed for 30 seconds, is shown as `interrupted`: killed, or the machine stopped. While systemd cannot say how `lanting-update` is, no run is taken for interrupted or failed. A run that ended before it wrote its state (refused before it began: another update holding the lock, say, or a `lanting` that could not be run) is shown as failed at the step `launch`, with the last lines the journal holds of the unit `lanting-update` (what it printed and what systemd said of it, as plain text); that is kept in the gateway's memory only. `systemd-run` is given `--no-block`: it answers once systemd has queued the run's start, and how the run goes is read from `systemctl show -p LoadState -p ActiveState -p Job -p StateChangeTimestampMonotonic lanting-update` and the run's state. A unit that is loaded or has a job (queued, starting) is never taken for a run that failed; only a unit gone (`--collect` unloads it once it ends) with no state of the run, for a moment, is. When `systemd-run` gives no answer in 40 seconds, or says that asking systemd timed out, the gateway cannot tell whether systemd started the run: it answers `202` with `start_unknown` in the run, and keeps looking; once the unit or the run's state is seen, the run is taken for started, and if neither is seen for 30 seconds, for not started. When `systemd-run` fails otherwise, the gateway looks at the unit at once: there, the run is taken for started (`202`); not there, it answers `503` with what `systemd-run` said, and keeps looking all the same (the run has `start_unknown`), as systemd may have queued it: the unit or the run's state seen within 30 seconds, it is taken for started after all, and otherwise for not started.

Backups are listed from the `HOME` of the gateway's service (`/root` as install.sh sets it up), newest first: the files named as `lanting backup` and `lanting update` name them, links and other files left out, with their time, size, path, what made them and what is missing from them, from the note beside each (a backup from before notes is listed from its name). Each comes with the commands that restore it on the server, in the gateway's own environment: stop the gateway; put back the release that made it when that is needed (a backup made before an update, by a release other than the one that runs, or a backup made by a newer release), with the install.sh of that release's tag, which installs that release's own binaries or fails; restore with `lanting restore --force`, only if `lanting --version` then says that release (otherwise nothing is restored and it says why); and start the gateway. **No backup can be downloaded from the dashboard**: each holds everyone's chats and files.

| Request | What it does |
|---|---|
| `GET /settings/update` | `{current, check: {auto, checked_at, latest, newer, notes, url, published_at, error, cached, components, components_at, components_error, components_pending}, dashboard: {enabled, available, reason, reason_text}, run}` |
| `POST /settings/update/check` | looks for the latest release now and starts checking the components; answers as `GET`, `cached: true` when it did not look again, `components_pending: true` while the components are checked |
| `POST /settings/update/start` | `{"release": "v0.4.2", "confirm": true}`: `202 {run}`; 400 for a body not so; 403 off or not possible here; 409 while a run goes, while it is not known yet whether the last one began, or when the release is not the one the gateway found; 503 when `systemd-run` fails and the unit is not there (the run is looked for still, see above), or systemd cannot say how `lanting-update` is, or the lock of `lanting update` cannot be read |
| `GET /settings/update/run` | `{run}`, to follow a run |
| `GET /settings/backups` | `{dir, keep, free_bytes, items: [{name, path, bytes, created_at, kind, for_release, made_by, incomplete, restore}]}` |
| `POST /settings/backups` | `{"confirm": true}`: `202 {run}`, a backup alone; refused as `POST /settings/update/start` is |

The bodies of these requests are 8 KiB at most. `run` is the state as `lanting` writes it (`outcome`, `step`, `steps`, `backup`, `components`, `gateway_updated`, `error`, `log` and the rest), or `null` before the first, with `effective` (`running`, `succeeded`, `failed`, `rolled_back` or `interrupted`) and `active` (something of it runs: its unit, its lock or its process); a run at the step `launch` whose start is not known has `start_unknown`, saying why. Only the operator may use these, and a page of another site may not, whether or not the dashboard asks for a login (see above for requests that come from no page).

The gateway audits `update.started` and `backup.started` when a run starts (or, when `systemd-run` gave no answer or failed, once the run is seen to have started, also by a gateway the update started again); `update.start_failed` (`run_id`, `from`, `to`, `error`) and `backup.start_failed` (`run_id`, `error`) when it did not start, which is known only once it has been looked for 30 seconds. A `lanting` that systemd cannot run is not a start that failed: `systemd-run --no-block` has queued it, so it gets `update.started` or `backup.started`, then `update.finished` (`failed`, step `launch`) or `backup.failed` with the journal's last lines; and when it ends, `update.finished` (with how it ended, the version that runs then, the backup and the components), `backup.made` (`trigger` is `update` or `dashboard`) and `backup.failed`, recorded for whoever started it. A run taken for not started whose state turns up after all (`systemd-run` refused it, but systemd had started it) gets its `update.started` or `backup.started` then, with `"corrects": "update.start_failed"` (or `backup.start_failed`), and its end events when it ends, as any run. Each is recorded at most once: the gateway notes what of a run it audited (its start not known, its failed start, its late start, its end) before it records those events, in its memory and in `update/audited` (the last 50 runs, and always the latest), so a gateway stopped between the two, or started again by the update, loses them rather than records them twice.

## The gateway's audit log

The gateway's operator reads what was done to the whole gateway, by anyone, on the **audit log** page that the settings page links to (`/settings/audit`; `GET /settings/audit-log`): updates and backups (`update.*`, `backup.*`, above), sign-ins, failed ones, sign-outs and links (`login.*`), accounts (`user.added`, `user.disabled`, `user.enabled`, `user.operator_made`, `user.operator_removed`, `user.line.*`, `user.reach_list.updated`), teams made, deleted, opened to all or given a lead (`team.created`, `team.deleted`, `team.opened`, `team.lead_set`), and the gateway's settings (`llm.models.updated`, `settings.media.changed`, `secrets.protect.changed`, `skill_rules.updated`, `shared_skill.*`, `dreaming.defaults.changed`, `workspace.browse.changed`, `tasks.switched`), and packs (`pack.*`: installed, updated and removed on the server with `lanting pack`, their settings changed, and packs enabled and disabled for agents). What is done in a team or by an agent is not in it, nor anyone's own settings: a team's admins read the team's on its page, and each person their own (`GET /me/audit-log`). These events are picked by name, not for having no team and no agent, which is also true of an event whose team or agent was deleted since. Each shows who did it, by name, and a sign-in the address it came from, which finds the others from it when clicked; the **address** box finds them by an address or its beginning. The update section's last run still says who started it.

`GET /settings/audit-log` answers `{entries: [{id, team_id, user_id, agent_id, action, details, created_at}], next_before, next_before_id}`, newest first, 100 (`?limit=`, at most 500) at a time; `?action_prefix=login.` keeps the actions that begin so, `?user_id=` those of one person, `?ip=` the sign-ins from an address, or from addresses whose text begins so (`?ip=203.0.113.`; as text, `?ip=1` matches 1.x, 10.x and 100.x; see [Accounts](accounts.md#accounts) for which address is recorded), and `?before=` and `?before_id=` with a page's `next_before` and `next_before_id` give the page after it (`?before=` alone, what is older than that millisecond). Anyone but the operator is refused (403). With `trust_header` nobody is the operator, so nobody reads it on the dashboard.
