# Configuration

**English** | [简体中文](../zh/configuration.md)

Gateway config lives at `~/.config/lanting/config.toml`:

```toml
listen = "127.0.0.1:8080"
db_path = "~/.local/share/lanting/lanting.db"
```

Memory, skills and past chats are searched by keyword. `[embedding]`, which earlier releases read for vector search, is ignored since v0.3.3: a config that still has it starts, with a warning, and the section can be removed.

Config edits are picked up live: `allowed_origins`, `dashboard_urls`, `[local_access]`, `[llm] default_model`, `[[llm.models]]`, `[channels]` and `[[bindings]]` apply in place, while every other change (`listen`, `db_path`, paths, ...) is logged as needing a `lanting gateway restart` to apply — the gateway never restarts itself. Of `[channels]`, who may reach a bot (`dm_policy`, `allow_from`, `group_policy`, `allow_groups`, `admins`, `bot_username`) applies to its next message. An account added can connect at once; an account dropped, or given another `adapter_token_ref`, has its adapter's session closed and what was kept for it (replies waiting for the adapter to resume) dropped, so the adapter connects again and is let in by the new token or refused. A change to `[[bindings]]` routes the next message, and lets the agent bound now send, with no session closed. `[workspace] browse`, `[tasks] enabled`, `[channel_texts]`, `[transcription]`, `[video]`, `[attachments]` and `[agents] memory_total_mb` and `memory_reserve_mb` apply in place too. Per-agent resource limits come from the agent's role policy, not a global config block; `[agents]` caps the memory of all agents together.

<a id="local-access"></a>
## Users of the host

Without signing in, root, the user the gateway runs as and members of the groups `sudo` and `wheel` use the management API and the dashboard from the gateway's host (see [Who is trusted on the gateway's host](security.md#local-users)). `[local_access]` lets in others, by name or uid (`33` or `"33"`):

```toml
[local_access]
users = ["www-data", "ada"]   # a reverse proxy's user, a colleague's
```

It applies in place, and can stand at the end of the file. A user named here can do everything the operator can, so never name an adapter's. You need it for:

- a **reverse proxy on this host with `trust_header`**: the user it runs as (nginx: `www-data` on Debian and Ubuntu, `nginx` on others; Caddy: `caddy`; `ps -o user= -C nginx` tells). It works without, but then other users of the host may set the identity header too, and the gateway warns as it starts. Once `users` names someone, a colleague say, only those named are taken for the proxy, so name the proxy's user too;
- a **reverse proxy to the dashboard with no login of Lanting's**, one that asks for a password itself, say. Turning on [Lanting's login](accounts.md#accounts) instead needs no entry;
- **monitoring** that asks for more of `listen` than `/healthz`, which answers everyone, as a user of its own;
- **people who are not administrators of the host** and use `lanting`, `curl` or an SSH tunnel to the dashboard with the login off;
- a **gateway in a container** that a program outside it reaches over the container's network namespace: its user shows as uid 65534, `nobody`. An LXD proxy device connects as the container's root and needs no entry.

Users and groups are read from `/etc/passwd` and `/etc/group` alone: Lanting's binary is static, and asks neither SSSD nor LDAP. So people from a directory service are refused, administrators too, until they are listed, by uid (`id -u` tells it); and someone whom a file in `/etc/sudoers.d` lets use `sudo` without being in the group `sudo` or `wheel`, as the default user of some cloud images, is refused until listed. `sudo lanting` works for both. When these files cannot be read, only root, the gateway's own user and listed uids get in.

Which user a connection is of, the gateway learns from the kernel: from `sock_diag`, or where that knows nothing (a kernel without the module `tcp_diag`), from `/proc/net/tcp`. A user that is refused is logged once a minute at most.

`"*"` lets in every user of the host, the adapters' too, as before 0.4.6: only for a host where nothing handles strangers' input, or where the kernel does not tell the gateway whose a connection is.

## Agents' memory

Each agent's memory limit (`resource_limits.memory_mb` of its policy) is a ceiling, not a reservation: ten agents of 1536 MB fit in their limits and not in a host of 8 GB, and a browser page an agent opens can hold several hundred MB in each chat that opens one. `[agents]` caps all agents together, as the `memory.max` of their parent cgroup, `/sys/fs/cgroup/lanting`:

```toml
[agents]
memory_total_mb = "auto"   # or a number of MB; 0 for no cap
memory_reserve_mb = 1024   # what "auto" leaves of the host
```

`"auto"`, the default, is the host's memory (`MemTotal` of `/proc/meminfo`, which inside an LXD container is the container's) less `memory_reserve_mb`, which is left for the gateway, the channel adapters and the system. A cap is at least 512 MB, the limit of one agent of the default policy. Settings that come to no valid cap (a reserve as large as the host, or a cap below 512 MB) are not applied: the gateway logs why and the agents keep the cap they had. The gateway writes the cap when it starts and when the config changes, with no agent restarted, and logs the cap, the host's memory and what the agents use. A cap lowered below what the agents use makes the kernel reclaim their memory and then OOM-kill processes inside the agents' cgroups only, never the gateway or anything else on the host. The gateway writes the cap off its request handling, as the write returns only once the agents are under it, and logs what the agents used before and after and how many processes were killed. Agents run without cgroups only with `LANTING_SPAWNER=subprocess`, and then nothing is capped.

`lanting doctor` shows the cap in force, what the agents use, and what config.toml comes to when the gateway has not applied it yet. It warns when the settings cannot be applied, and when the memory limits of the agents running now add up to more than the cap (or the host's memory, with no cap), or one of them has none: agents rarely peak together, so this is a warning, not an error. Doctor adds up the `memory.max` of the running agents' cgroups, as an agent's limit comes from its role, its team and its own settings, which only the gateway combines; agents that are not running are not counted. The metrics have the cap and the use too (see [Metrics](dashboard.md#metrics)).

The gateway sets its own `oom_score_adj` to -900 when it starts (one already lower, as systemd's `OOMScoreAdjust=` sets, is kept), and every process it starts (agents, and its own helpers: the page converter of `web_fetch`, wake-checks, `claude -p`, the network and update tools) starts with +500 instead of inheriting the gateway's, so a host that runs out of memory kills those before the gateway, the channel adapters or sshd. That is always on. Lowering its own needs `CAP_SYS_RESOURCE` in the host's user namespace, which root on the host has and root in an unprivileged container (LXD and the like) does not: there the gateway logs that it cannot and keeps its score, and the processes it starts, still at +500, can lower theirs back as far as the gateway's.

## Web search

Agents get a `web_search` tool that the gateway runs for them, so it works for agents without network egress and the search key never enters the sandbox. The tool returns titles, URLs, excerpts and publication dates, and agents are told to cite the URLs as plain links. With the default `provider = "auto"`, each agent owner's searches use the first of these they have a key for:

1. a Brave, Tavily or Exa key, added as a credential under `search:brave`, `search:tavily` or `search:exa` (`lanting credential add search:brave <key>`);
2. their OpenRouter LLM key, through OpenRouter's Exa-backed web search (about $0.007 per search on OpenRouter credits), when an `openrouter:` model is listed. The search runs through `[search] openrouter_model`, else the default model if it is an OpenRouter one, else the first listed OpenRouter model;
3. a SearXNG instance at `searxng_url`, which needs no key (enable its `json` format).

If a backend fails (quota, outage, rejected key), the next one is tried. Without any of them the tool is not offered; `lanting doctor` and `GET /search` show which backend is used. Each search is recorded in the audit log as `web.search` with its query, and a user's agents may run `per_user_per_minute` searches per minute together. The policy permission `can_search_web` (on by default) removes the tool. Applies on `lanting gateway restart`:

```toml
[search]
provider = "auto"            # or off, brave, tavily, exa, openrouter, searxng
searxng_url = "http://127.0.0.1:8888"
max_results = 5              # 1 to 10; the agent can ask for a number
per_user_per_minute = 20     # 0 lifts the limit

[search.base_url]            # optional: brave, tavily, exa
brave = "https://search-proxy.internal.example"
```

<a id="reading-web-pages"></a>
## Reading web pages

Agents also get a `web_fetch` tool that the gateway runs for them: the agent gives a URL and what it wants to know, the gateway reads the page and answers from it with a model call, and the agent gets the answer rather than the page. It works for agents without network egress, and a long page costs the agent's context only the answer.

- The gateway upgrades `http` to `https`, refuses URLs with a user name or password, and connects only to public addresses (checked after DNS resolution and on every redirect, with the same ranges as the agent firewall plus the gateway host's own addresses). It follows redirects on the same host; a redirect to another host is returned to the agent, which can read it with another call.
- HTML is converted to Markdown with links made absolute, PDFs to text, Word documents, spreadsheets and presentations (with their speaker notes) to Markdown as when they are sent in a chat, and text and JSON are read as they are; a PDF without a text layer (a scan) is answered as one, since `web_fetch` reads text only; legacy charsets such as GBK are decoded. Pages are read up to 10 MB, and the answer covers 100,000 characters of the page at a time; the result tells the agent the offset to read further. Converted pages are cached for 15 minutes, per agent.
- Pages are parsed in a child of the gateway binary, started before its async runtime, with no network (its own network namespace), no new privileges, 1 GB of address space, 20 s of CPU time and no file writes, and killed after 30 s; under a root gateway it runs as `nobody`. A gateway running as another user needs unprivileged user namespaces for the child, and `web_fetch` fails without them; the gateway checks this at start and logs a warning. The child can still read files its user may read, so keep the gateway's files private. The page URL goes to it on stdin, not in its arguments. A page that crashes or stalls the parser fails that call only. Converted text is kept up to 8 MB per page, and the 15-minute cache holds at most 128 MB.
- The answer comes from `[fetch] model` when the agent's `allowed_models` allow it and its owner has a credential for that provider, else from the agent's own model, and is billed like the agent's own calls: to the agent owner's credentials and the agent's token budget. The whole call is limited to 75 s.
- An agent can read only URLs the gateway saw arrive from outside its model: in messages users sent it (WebChat and channels), in `web_search` results, as links on pages it read that way, or as a redirect target, for 24 hours since the gateway started. Its model's own text and other tools' output (a shell command, a file, an MCP server) never add one, so the model cannot put data from the agent into a URL of its choosing. Domains on the policy's `network_policy.allowed_domains` (a domain matches its subdomains) can be read without that, with any path and query; links and redirects on pages read only because their domain is allowed are not recorded, since such a page may echo what the model put in the URL. `blocked_domains` are never read. A refused URL is not echoed back.
- Each call that passes the policy and rate checks is recorded in the audit log as `web.fetch` with the URL, and a user's agents may read `per_user_per_minute` pages per minute together. The policy permission `can_fetch_web` (on by default) removes the tool; upgrading turns it off for roles and agent overrides that had turned off `can_search_web` or `can_access_network`. Applies on `lanting gateway restart`:

```toml
[fetch]
model = "openrouter:deepseek/deepseek-v4.1-flash-1017"   # optional, one of [[llm.models]]
per_user_per_minute = 30     # 0 lifts the limit
```

Allowed and blocked domains are set at several levels and only add up: an agent gets every level's entries, and a blocked domain wins over an allowed one.

- The operator blocks domains for every agent with `[network] blocked_domains = ["example.com"]` (applies on restart).
- Team admins set `network_policy.allowed_domains` and `blocked_domains` in a role's policy; they apply to the members' agents. A member in several roles gets the blocked domains of all of them.
- Each user keeps lists for all their own agents (`GET` and `PUT /me/domains`, or the agent settings page), and each agent has its own (`PATCH /agents/{id}/web` with `allowed_domains` and `blocked_domains`). Neither can remove an entry set above it.

An entry is a domain such as `example.com` (covering its subdomains) or `*.example.com`, in ASCII (punycode for international names), with at least one dot; a list holds at most 500. Lists apply to `web_fetch` at once: the gateway resolves them on every call. If a user's own lists cannot be read, that user's agents cannot use `web_fetch` until they can.
