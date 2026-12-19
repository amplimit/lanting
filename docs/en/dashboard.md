# Dashboard

**English** | [简体中文](../zh/dashboard.md)

The gateway serves the dashboard of its own release, with nothing else to
install or start: open `http://localhost:3000`, create an agent, and start
chatting. It is served on `dashboard_listen` in config.toml
(`"127.0.0.1:3000"` by default, `""` for none), with the management API under
`/api` and the web chat under `/ws` on the same origin.

It asks for no login until you turn it on: whoever can open it can do
everything. Without `trust_header` it answers only requests
addressed to `localhost`, `127.0.0.1` or `[::1]` (or to an origin listed in
`allowed_origins`), so a web page whose host name leads to 127.0.0.1 cannot
use it; the management API on `listen` checks the same. From another machine use an SSH tunnel
(`ssh -L 3000:127.0.0.1:3000 <server>`), or put a proxy in front and let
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

## Updating and backing up

The gateway's operator can update Lanting and back it up from the dashboard (the page comes in a later release; the gateway already serves its API, below). `update_from_dashboard = false` in config.toml turns that off, and `backups_kept` (5 by default) says how many backups are kept; both apply at once, without a restart. The dashboard shows the setting but cannot change it.

An update from the dashboard is `sudo lanting update` run for you: it backs up first (always, to the `HOME` of the gateway's service), installs the release, restarts the gateway, then updates the channel adapters (see [Upgrading](install.md#upgrading)). The gateway starts it with `systemd-run` as the transient unit `lanting-update`, outside its own service, which the update restarts; its output is in the journal (`journalctl -t lanting-update`). Only one runs at a time: none starts while `lanting-update` is loaded or a `lanting update` on the server holds its lock. The release installed is the newest the gateway found when it last looked, which must be the one the page showed and newer than the gateway: no older release, and not the same one again. Where it is downloaded from is for `lanting update` to say, not the page. The operator confirms once, seeing the release, that agents restart and where the backup goes; no password is asked again.

The dashboard can start a run only where all of these hold; otherwise it says why, as one of these reasons:

| Reason | What is missing |
|---|---|
| `disabled` | `update_from_dashboard = false` |
| `not_root` | the gateway runs as root |
| `not_systemd_unit` | the gateway is the main process of the systemd unit `lanting` |
| `no_systemd_run` | `systemd-run` is on the server |
| `old_systemd` | systemd is 236 or newer |
| `no_cli` | `lanting` is beside the gateway's binary |
| `cli_unsafe` | that `lanting` and its directory are root's, and no one else can write to them |
| `no_release_for_arch` | Lanting publishes a release for this machine (x86_64 or aarch64) |

The gateway looks for a newer release once a day (`update_check = false` turns that off), and when the operator asks; a look asked for within two minutes of the last is answered with what that found (GitHub answers 60 calls an hour from an address that does not sign in). Asked for, it also runs `lanting update --check --json` to say what would become of each component.

How a run goes is read from the state `lanting` writes (`update/state.json` in the gateway's data directory); the gateway writes none of it. A run that says it runs, while nothing of it does (its unit, its lock, its process) and its state has not changed for 30 seconds, is shown as `interrupted`: killed, or the machine stopped. A run that ended before it wrote its state (refused before it began: another update holding the lock, say) is shown as failed at the step `launch`, with the journal's last lines; that is kept in the gateway's memory only.

Backups are listed from the `HOME` of the gateway's service (`/root` as install.sh sets it up), newest first: the files named as `lanting backup` and `lanting update` name them, links and other files left out, with their time, size, path, what made them and what is missing from them, from the note beside each (a backup from before notes is listed from its name). Each comes with the commands that restore it on the server, in the gateway's own environment: stop the gateway, put back the release that made it when that is needed (a backup made before an update, by a release other than the one that runs, or a backup made by a newer release), `lanting restore --force`, and start the gateway. **No backup can be downloaded from the dashboard**: each holds everyone's chats and files.

| Request | What it does |
|---|---|
| `GET /settings/update` | `{current, check: {auto, checked_at, latest, newer, notes, url, published_at, error, cached, components, components_at, components_error}, dashboard: {enabled, available, reason, reason_text}, run}` |
| `POST /settings/update/check` | looks now; answers as `GET`, `cached: true` when it did not look again |
| `POST /settings/update/start` | `{"release": "v0.4.2", "confirm": true}`: `202 {run}`; 400 for a body not so; 403 off or not possible here; 409 while a run goes, or when the release is not the one the gateway found |
| `GET /settings/update/run` | `{run}`, to follow a run |
| `GET /settings/backups` | `{dir, keep, free_bytes, items: [{name, path, bytes, created_at, kind, for_release, made_by, incomplete, restore}]}` |
| `POST /settings/backups` | `{"confirm": true}`: `202 {run}`, a backup alone |

`run` is the state as `lanting` writes it (`outcome`, `step`, `steps`, `backup`, `components`, `gateway_updated`, `error`, `log` and the rest), or `null` before the first, with `effective` (`running`, `succeeded`, `failed`, `rolled_back` or `interrupted`) and `active` (something of it runs: its unit, its lock or its process). Only the operator may use these, and only from the dashboard's own page (or one in `allowed_origins`), whether or not the dashboard asks for a login. The gateway audits `update.started` and `backup.started` when it starts a run, and when it ends, `update.finished` (with how it ended, the version that runs then, the backup and the components), `backup.made` (`trigger` is `update` or `dashboard`) and `backup.failed`, each once, recorded for whoever started it.
