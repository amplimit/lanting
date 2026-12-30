# Dashboard
<a id="dashboard"></a>

[English](../en/dashboard.md) | **简体中文**

网关自带与其版本对应的 Dashboard，无需另行安装或启动：
打开 `http://localhost:3000`，创建一个 Agent，即可开始聊天。
它在 config.toml 的 `dashboard_listen` 上提供服务
（默认 `"127.0.0.1:3000"`，设为 `""` 则不提供），管理 API 位于同源的
`/api` 下，网页聊天位于 `/ws` 下。

在你开启登录之前，它不要求登录：此时它只对 root、网关主机的管理员和你列出的用户开放
（见[网关主机上信任谁](security.md#local-users)），他们可以做任何事；主机上的其他用户会得到 403。未设置 `trust_header` 时，它只响应发往
`localhost`、`127.0.0.1` 或 `[::1]`（或 `allowed_origins` 中列出的 origin）的请求，
因此主机名解析到 127.0.0.1 的网页无法使用它；`listen` 上的管理 API 也做同样的检查。
从其他机器访问时，请使用 SSH 隧道
（`ssh -L 3000:127.0.0.1:3000 <server>`，以 root 或管理员身份登录），或在前面放一个代理并让大家登录：
使用 [兰亭自己的账号](accounts.md#accounts)，或[你们的单点登录](accounts.md#multi-user-mode-behind-an-sso-proxy)。

它可以显示为 English 或中文，由每个用户在侧边栏底部选择，
并随用户保存在网关上（`PUT /me/language`，加上
`{"language": "zh"}`，`null` 表示跟随浏览器的语言），因此换到
另一个浏览器也会沿用；在用户选择之前，由浏览器的语言决定。网关
自己给出的回答（错误、拒绝）保持网关原本的说法。Dashboard 的
语言与 Agent 的语言（`config.language`，见 [语言](chats.md#language)）相互独立，
后者决定兰亭为该 Agent 编写内容所用的语言。

在语言下方，每个用户可以用同样的方式选择外观：浅色、深色或跟随系统
（`PUT /me/theme`，加上 `{"theme": "dark"}`，`null` 表示跟随系统），
在用户选择之前，由系统的设置决定。

从源码构建的网关，如果先构建了 Dashboard（在 `apps/dashboard` 中运行
`npm ci && npm run build`，需要 Node.js 22.13+；install.sh 检测到 npm 时会自动执行），
就会将其嵌入；否则该端口会提示如何构建。开发服务器（`npm run dev`）请参阅
[apps/dashboard/README.md](../../apps/dashboard/README.md)。

<a id="usage"></a>
## 用量

Dashboard 的 **usage** 页面（`GET /usage?days=30`）显示调用者的模型调用用量，时间范围从 7 天到一年：调用次数和 token 数，以及对 `[[llm.models]]` 条目设有 `price` 的模型（见“配置”）以美元计的费用，包括总计以及按天、按 Agent 和按模型的细分。天数按完整的 UTC 日计算。每次调用都计入所请求的模型（以 `[[llm.models]]` 中的名称为准），从提供商提示词缓存读取和写入的输入 token 分开计价；这两点都从 v0.2.9 开始记录，因此此前的调用计入提供商返回的名称（通常不是已配置的名称，因此没有定价），其缓存 token 按输入价格计算。仍在进行中、或提供商未报告用量的调用，按为其预留的量（即上限）计算，页面会显示这类调用的数量。通过搜索后端（Brave、Tavily、Exa）进行的搜索单独统计，不算作模型调用。删除凭据时，其上的用量会保留，计为不经凭据的用量。未设置 `trust_header` 时，网关的运维者（其第一个用户，在网关首次启动时创建：在单用户网关上就是你；见[账号](accounts.md#accounts)）可以查看任意用户或所有人的用量（`?user=<id>` 或 `?user=all`），并附有按用户的合计；设置 `trust_header` 时，每个人只能看到自己的用量。团队管理员保留团队的用量页面。

<a id="metrics"></a>
## 指标

在 config.toml 中设置 `metrics_listen`（例如 `"127.0.0.1:9464"`；默认为空，即不提供），网关便会在该地址的 `/metrics` 上以文本格式提供 Prometheus 指标，且无需登录：请将其限制在回环地址或只有你的 Prometheus 能访问的网络上（不是回环地址时网关会发出警告，但仍会提供服务，这一点与 `listen` 不同）。它必须使用独立的端口，并在 `lanting gateway restart` 时生效；如果端口被占用，网关会提示并在没有指标的情况下运行。计数器在网关启动时从零开始：

- `lanting_build_info{version}`、`lanting_uptime_seconds`；
- `lanting_agents_connected` 和 `lanting_channel_adapters_connected`，当前值；
- `lanting_agents_memory_limit_bytes` 和 `lanting_agents_memory_bytes`，所有 Agent 共同的内存上限及其当前用量（其父 cgroup 的 `memory.max` 和 `memory.current`；未设上限时为 `+Inf`，见 [Agent 的内存](configuration.md#agents-memory)）；Agent 没有 cgroup 时不提供；
- `lanting_llm_calls_total{provider, model, outcome}`，为 Agent 发起的 LLM 调用，对提供商的每次调用只计一次，无论尝试了多少个凭据（网关缩短后重新发送的请求会再计一次；`web_fetch` 尝试的每个模型也各计一次）。通过 OpenRouter 进行的网页搜索不计入此处，网关自身的调用（例如检查模型）也不计入。`outcome` 为 `ok`、`no_credential`、`unavailable`、`upstream_error`、`transport_error`、`budget_exhausted` 或 `other_error`；
- `lanting_llm_tokens_total{provider, model, direction}`，有应答的调用的输入 token（含缓存读取和写入）和输出 token；
- `lanting_channel_messages_total{channel, direction}`，适配器传入的消息（全部，包括被拒绝的）以及写给适配器的回复（分段发送的回复每段都计数；适配器重连后重写的回复只计一次）；
- `lanting_cron_runs_total{outcome}`，定时任务的运行次数：`success`、`failure`（也包括无法发送给其 Agent 或其输出无法保存的情况），或被唤醒检查 `skipped`。

每个提供商最多记录 1000 个模型，渠道最多 1000 个；超出后新出现的一律计为 `__other__`。

<a id="browsing-an-agents-workspace"></a>
## 浏览 Agent 的工作区

Agent 的所有者可以在 Dashboard（Agent 的 **workspace** 页面）中浏览其工作区中的文件：目录、就地显示的文本和图片，以及可下载的任意文件。该功能只读，且默认关闭，需网关允许：

```toml
[workspace]
browse = true   # 默认 false
```

Dashboard 的 **settings** 页面可开启或关闭它并写入 config.toml（开启 `trust_header` 时只能通过文件修改）；修改立即生效。开启时，每个 Agent 都有该页面，除非其所有者在 Agent 设置页面关闭（`PUT /agents/{id}/workspace/access`）；关闭时，所有 Agent 都没有该页面，Agent 的设置也无法开启它。只有所有者可以浏览，且不能从其他站点的页面访问。工作区中的链接会列出其指向但从不跟随；Agent 的数据库和 `.lanting` 从不列出或发送（按名称判断：Agent 复制到别处的副本会像普通文件一样显示，因为 Agent 本来就能读取它们）；超过 50 MB 的文件不会发送；图片就地显示，其他内容均作为下载发送。变更记入审计日志 `workspace.browse.changed` 和 `agent.workspace_browse.changed`。

<a id="packs"></a>
## 能力包

运维者的 **能力包** 页面（`/packs`）列出服务器上已安装的能力包、它们的设置（在这里编辑），以及为之启用了各能力包的 Agent；Agent 的设置页有一个 **能力包** 面板，运维者在这里为该 Agent 启用或停用能力包，并先看到将要发生的变化。能力包在服务器上用 `sudo lanting pack` 安装、升级和移除，从不在 Dashboard 上进行：页面给出这些命令。见[在仪表盘上](packs.md#on-the-dashboard)。

<a id="chat-apps"></a>
## 聊天应用

运维者的**聊天应用**页面（`/chat-apps`）用来接入 Agent 在其中回复的 Telegram、Lark / 飞书和 Discord 机器人：用凭证添加一个，选择它的 Agent 和谁能给它发消息，网关就会运行它的适配器。密钥只输入一次，此后不再显示，只能替换。适配器在服务器上用 `sudo lanting channel install <kind>` 安装，从不在仪表盘上安装：缺少适配器时页面会给出这条命令。见[在仪表盘上](channels.md#chat-apps-on-the-dashboard)。

<a id="updating-and-backing-up"></a>
## 升级与备份

网关的运维者可以在 Dashboard 设置页面的 **升级** 和 **备份** 两部分中升级 Lanting 并备份；其他人看不到这两部分。config.toml 中的 `update_from_dashboard = false` 关闭这一功能，`backups_kept`（默认 5）是保留的备份份数；两者都立即生效，无需重启。Dashboard 只显示这个开关，不能修改它。

**升级** 显示正在运行的版本、网关上次检查新版本的时间，以及用于重新检查的 **立即检查**（距上次检查不到两分钟时，显示的是那次检查的结果）。有新版本时，可以展开它的发布说明（以 Markdown 渲染，不含原始 HTML，并附有 GitHub 上该版本的链接），组件表列出每个组件将会如何变化：扩展包需要在服务器上运行它自己的 `setup.sh` 来升级。**备份并升级** 只确认一次，不需要密码：对话框写明要安装的版本、网关和所有 Agent 会重启且正在进行的对话会中断、备份放在哪里以及还有多少空间、随后会删除哪些旧备份；勾选确认后开始。之后页面逐步显示运行进度和最近的输出；网关重启期间会有一段时间没有响应，页面会继续询问，最长 15 分钟。结束后页面说明结果：已升级（重新加载页面以使用新版 Dashboard）、已回滚、失败或已中断，并附错误信息和升级前做的备份。运行已进行到安装这一步时，还会附上恢复这份备份的命令（默认折叠），并先说明何时才需要恢复：只有在网关起不来，或者回滚后的旧版本因为数据库已被新版本迁移而无法正常工作时；恢复会丢失备份之后产生的所有对话、记忆和文件。结束超过一天的运行只显示为一行，可以展开；完整输出可在服务器上用 `journalctl -u lanting-update` 查看。Dashboard 无法在这里发起升级时，按钮不可用并说明原因（见下文）；`update_from_dashboard = false` 时，页面提示在服务器上运行 `sudo lanting update`。

**备份** 列出所有备份：时间、大小、由什么产生（升级到某个版本之前、单独备份，或说明文件出现之前的旧备份）、可复制的完整路径、不完整的备份缺了什么，以及每份备份的恢复步骤：在服务器上运行的命令，每行一条，都可以复制。**立即备份** 确认一次后制作一份备份，期间一切照常运行。备份不能从页面下载。

谁是运维者，决定了谁能发起。未开启登录的单用户网关上，从回环地址访问它的 root、服务器管理员（`sudo` 和 `wheel` 组）以及 `[local_access]` 中的用户是运维者（见[网关主机上信任谁](security.md#local-users)），而不带 `Origin` 头的请求（例如用 `curl` 访问 `listen`）不算其他站点的页面：因此 `update_from_dashboard` 开启时（默认如此），**他们可以发起一次备份，或升级到兰亭官方的最新版本**；服务器上的其他用户不能。设置了 `trust_header`（单点登录）时没有人是运维者，这些功能都不可用：请在服务器上升级。

从 Dashboard 发起的升级就是替你运行 `sudo lanting update`：先备份（总是备份，备份到网关服务的 `HOME`），安装该版本，重启网关，再升级各渠道适配器（见[升级](install.md#upgrading)）。网关用 `systemd-run` 以临时单元 `lanting-update` 启动它，不在网关自己的服务之内，因为升级会重启那个服务；网关自己用的代理（`HTTPS_PROXY`、`HTTP_PROXY`、`ALL_PROXY` 和 `NO_PROXY`，大小写均可）也会传给它，经由只有 root 能读的文件（数据目录下的 `update/env`，所在目录会被设为只属于 root、0700，且从不经由链接访问），因此代理地址中的密码不会出现在命令行上，也不会出现在 `systemctl show` 给任何人看的内容中；看到运行的单元已起来（systemd 在启动运行的进程之前读取该文件）或运行已写下状态之后，以及运行没有启动或已结束时，网关会删除这个文件；但 `lanting-update` 的启动任务仍在排队、进程尚未启动时，或 systemd 说不清时，绝不删除。它的输出在 journal 中（`journalctl -u lanting-update`）。同一时间只运行一个：`lanting-update` 还在（已加载，或有排队中的 job），或服务器上的 `lanting update` 持有它的锁时，都不会启动新的；systemd 说不清 `lanting-update` 的状况，或读不了那把锁时也不会（503）；网关还不知道它上次发起的运行是否已启动时也不会（409，最多 30 秒）。单元结束后（inactive 或 failed，没有 job）因仍被引用而保持加载达 30 秒的，视为已不在。安装的版本是网关上次检查时找到的最新版本，它必须就是页面显示的那个，且比网关新：不能降级，也不能重装同一版本。从哪里下载由 `lanting update` 决定，而不是页面。运维者看到版本、Agent 会重启以及备份位置后确认一次即可，不需要再输入密码。

只有以下条件全部满足时 Dashboard 才能发起；否则会给出以下原因之一：

| 原因 | 缺少的条件 |
|---|---|
| `disabled` | `update_from_dashboard = false` |
| `not_root` | 网关以 root 运行 |
| `not_systemd_unit` | 网关是 systemd 单元 `lanting` 的主进程 |
| `no_systemd_run` | 服务器上有 `systemd-run` |
| `old_systemd` | systemd 为 236 或更新 |
| `no_cli` | 网关二进制文件旁有 `lanting` |
| `cli_unsafe` | 该 `lanting` 及其目录属于 root，且其他人不可写；其路径中没有空白、引号、反斜杠、控制字符、`=`、`$` 或 `%` |
| `no_release_for_arch` | Lanting 为这台机器发布了版本（x86_64 或 aarch64） |

网关每天检查一次是否有新版本（`update_check = false` 关闭它），运维者要求时也会检查；距上次检查（包括每天的那次）不到两分钟的检查直接返回上次的结果（GitHub 对未登录的地址每小时只响应 60 次）。即使 `update_check = false`，运维者手动检查之后，`/auth/info` 的 `newer_release` 也会和每天检查之后一样有值。运维者要求检查时，网关还会用 `lanting update --check --json`（最长 90 秒）列出每个组件将会怎样：这一步在后台进行，响应不等它（完成之前 `components_pending: true`，之后再请求一次 `GET /settings/update`），且距上次组件检查不到两分钟时不再重复。`update_from_dashboard = false` 时完全不检查组件，响应中会说明原因。

运行的进度读取自 `lanting` 写下的状态（网关数据目录下的 `update/state.json`）；网关自己不写。如果状态显示仍在运行，而它的单元、锁和进程都已不在，且状态 30 秒没有变化，就显示为 `interrupted`（被终止，或机器停机）。systemd 说不清 `lanting-update` 的状况时，不会据此把任何运行判为中断或失败。在写下状态之前就结束的运行（例如另一次升级持有锁而被拒绝，或 `lanting` 无法执行）显示为在 `launch` 这一步失败，并附上 journal 中单元 `lanting-update` 的最后几行（它的输出和 systemd 对它的记录，只保留纯文本）；这只保存在网关的内存中。`systemd-run` 带 `--no-block` 运行：systemd 把启动任务排进队列它就返回，运行的情况读取自 `systemctl show -p LoadState -p ActiveState -p Job -p StateChangeTimestampMonotonic lanting-update` 和运行的状态。单元已加载或有 job（排队中、正在启动）时，绝不判为启动失败；只有单元已不在（`--collect` 会在它结束后将其卸载）、也没有该运行的状态并持续片刻，才判为失败。`systemd-run` 在 40 秒内没有回应，或报告询问 systemd 超时时，网关无法知道 systemd 是否已启动这次运行：它返回 `202`，运行中带有 `start_unknown`，并继续观察；一旦看到该单元或该运行的状态，就认为已启动；30 秒内两者都没有出现，就认为没有启动。`systemd-run` 因其他原因失败时，网关立即查看单元：单元在，就认为已启动（`202`）；不在，就以 `systemd-run` 的报错返回 `503`，但仍继续观察（运行带有 `start_unknown`），因为 systemd 可能已把它排进队列：30 秒内看到单元或运行的状态，就认为它其实已启动，否则认为没有启动。

备份列自网关服务的 `HOME`（按 install.sh 安装时是 `/root`），最新的在前：只列 `lanting backup` 和 `lanting update` 所用名称的文件，链接和其他文件不列；每份备份显示时间、大小、路径、由哪个版本生成以及缺少什么，这些来自它旁边的说明文件（说明文件出现之前的备份按文件名列出）。每份都附有在服务器上恢复它的命令，按网关自己的环境生成：停止网关；需要时装回生成它的那个版本（升级前的备份且生成它的版本与当前运行的不同，或由更新的版本生成的备份），用的是该版本 tag 下的 install.sh，它只安装该版本自己的预编译包，否则报错；用 `lanting restore --force` 恢复，但只在 `lanting --version` 确认是该版本时才恢复（否则什么也不恢复，并说明原因）；启动网关。**Dashboard 不能下载任何备份**：每份备份都包含所有人的聊天和文件。

| 请求 | 作用 |
|---|---|
| `GET /settings/update` | `{current, check: {auto, checked_at, latest, newer, notes, url, published_at, error, cached, components, components_at, components_error, components_pending}, dashboard: {enabled, available, reason, reason_text}, run}` |
| `POST /settings/update/check` | 立即检查最新版本，并开始检查组件；返回与 `GET` 相同，没有重新检查版本时 `cached: true`，组件检查进行中时 `components_pending: true` |
| `POST /settings/update/start` | `{"release": "v0.4.2", "confirm": true}`：`202 {run}`；请求体不符为 400；关闭或此处不可用为 403；已有运行、还不知道上一次是否已启动，或版本不是网关找到的那个为 409；`systemd-run` 失败且单元不在（仍会继续观察，见上文）、systemd 说不清 `lanting-update` 的状况，或读不了 `lanting update` 的锁时为 503 |
| `GET /settings/update/run` | `{run}`，用于跟踪运行 |
| `GET /settings/backups` | `{dir, keep, free_bytes, items: [{name, path, bytes, created_at, kind, for_release, made_by, incomplete, restore}]}` |
| `POST /settings/backups` | `{"confirm": true}`：`202 {run}`，只做备份；拒绝的情形与 `POST /settings/update/start` 相同 |

这些请求的请求体最多 8 KiB。`run` 是 `lanting` 写下的状态（`outcome`、`step`、`steps`、`backup`、`components`、`gateway_updated`、`error`、`log` 等），第一次运行之前为 `null`，另加 `effective`（`running`、`succeeded`、`failed`、`rolled_back` 或 `interrupted`）和 `active`（它的单元、锁或进程仍在）；处在 `launch` 这一步、启动情况未知的运行带有 `start_unknown`，说明原因。只有运维者可以使用这些接口，其他站点的页面不能发出，无论 Dashboard 是否要求登录（不来自任何页面的请求见上文）。

网关在运行启动时记入审计日志 `update.started` 和 `backup.started`（`systemd-run` 没有回应或失败时，则在看到运行已启动之后再记，被这次升级重启的网关也会补记）；没有启动时记入 `update.start_failed`（`run_id`、`from`、`to`、`error`）和 `backup.start_failed`（`run_id`、`error`），这要观察满 30 秒才能确定。systemd 无法执行的 `lanting` 不算启动失败：`systemd-run --no-block` 已把它排进队列，所以记的是 `update.started` 或 `backup.started`，随后是 `update.finished`（`failed`，步骤为 `launch`）或 `backup.failed`，附 journal 的最后几行；运行结束时记入 `update.finished`（含结束方式、当时运行的版本、备份和组件）、`backup.made`（`trigger` 为 `update` 或 `dashboard`）和 `backup.failed`，记在发起者名下。被判为没有启动的运行，如果之后还是出现了它的状态（`systemd-run` 报告失败，但 systemd 其实已启动它），网关会在那时补记它的 `update.started` 或 `backup.started`，带 `"corrects": "update.start_failed"`（或 `backup.start_failed`），结束时也和其他运行一样记结束事件。每个事件至多记一次：网关先在内存和 `update/audited` 中记下对这次运行已审计了什么（启动情况未知、启动失败、补记的启动、结束；保留最近 50 次运行，且总是保留最新一次），再记相应的事件，所以网关若恰好在两者之间停止，或被这次升级重启，这些事件会丢失，而不会重复记录。

<a id="the-gateways-audit-log"></a>
## 网关的审计日志

网关的运维者可以在设置页面链接到的**审计日志**页面（`/settings/audit`；`GET /settings/audit-log`）上查看对整个网关做过的操作，不论是谁做的：升级与备份（`update.*`、`backup.*`，见上文），登录、失败的登录、退出登录和链接（`login.*`），账号（`user.added`、`user.disabled`、`user.enabled`、`user.operator_made`、`user.operator_removed`、`user.line.*`、`user.reach_list.updated`），团队的创建、删除、对所有人开放和指定负责人（`team.created`、`team.deleted`、`team.opened`、`team.lead_set`），以及网关的设置（`llm.models.updated`、`settings.media.changed`、`secrets.protect.changed`、`skill_rules.updated`、`shared_skill.*`、`dreaming.defaults.changed`、`workspace.browse.changed`、`tasks.switched`），以及能力包（`pack.*`：用 `lanting pack` 在服务器上安装、升级和移除，修改设置，以及为 Agent 启用和停用能力包）。团队里做的事和 Agent 做的事不在其中，个人自己的设置也不在：团队管理员在团队页面上查看本团队的记录，每个人查看自己的记录（`GET /me/audit-log`）。这些事件按名称选出，而不是按“没有团队也没有 Agent”选出，因为团队或 Agent 事后被删除的事件也是这样。每条记录都显示操作者的名字，登录还显示它来自的地址，点击该地址即可找出来自同一地址的其他记录；**地址**框按地址或地址的开头查找。升级部分的上一次运行仍会显示是谁发起的。

`GET /settings/audit-log` 返回 `{entries: [{id, team_id, user_id, agent_id, action, details, created_at}], next_before, next_before_id}`，最新的在前，每次 100 条（`?limit=`，最多 500）；`?action_prefix=login.` 只保留以此开头的动作，`?user_id=` 只保留某个人的，`?ip=` 只保留来自某个地址或以此开头的地址的登录（`?ip=203.0.113.`；按文本匹配，`?ip=1` 会匹配 1.x、10.x 和 100.x；记录的是哪个地址见[账号](accounts.md#accounts)），`?before=` 和 `?before_id=` 分别加上一页的 `next_before` 和 `next_before_id` 得到下一页（只给 `?before=` 时，得到比那一毫秒更早的记录）。运维者以外的人会被拒绝（403）。启用 `trust_header` 时没有运维者，因此没有人能在 Dashboard 上查看它。
