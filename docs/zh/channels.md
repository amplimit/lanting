# 聊天渠道

[English](../en/channels.md) | **简体中文**

<a id="channel-adapters"></a>
## 渠道适配器

兰亭在 `/api/v1/channel` 提供一套稳定的 HTTP + WebSocket 协议，供外部适配器守护进程接入。适配器运行在兰亭的信任边界之外，负责在聊天平台与兰亭的传输格式之间进行转换。适配器发来的 id（发送者、群组、话题的 id）不能含 `|`，两个斜杠之间的部分也不能是 `.` 或 `..`，否则，解码 `%2F` 的代理会在聊天地址里把它合并掉：带这种 id 的消息会被网关丢弃。

| 适配器 | 仓库 | 状态 |
|---------|-----------|--------|
| Telegram | [lanting-channel-telegram](https://github.com/amplimit/lanting-channel-telegram) | 可用 |
| Lark / Feishu | [lanting-channel-lark](https://github.com/amplimit/lanting-channel-lark) | 可用 |
| Discord | [lanting-channel-discord](https://github.com/amplimit/lanting-channel-discord) | 可用（需网关 0.2.11 或更高版本） |
| Slack | — | 计划中 |

自 v0.2.13 起，`sudo lanting update` 会在更新网关之后更新本机上的适配器，每个适配器各自更新到其最新发布版本（见[升级](install.md#upgrading)）。

Lark / Feishu 适配器通过 Lark 的长连接（无需公网 URL）或 HTTP Webhook（`im.message.receive_v1`）接收 Lark 的事件。它回复私聊，以及群和群中的话题（thread）：在群中提及机器人、回复它的某条消息或发送命令，都算是向它发话，每个话题是一个独立的对话（见[群聊](#group-chats)）。配置方法、群聊所需的权限及其支持的消息类型见其 README。

Discord 适配器会回复私信和服务器频道中的消息：在频道中提及机器人，或回复它的某条消息，会开启一个帖子（thread），即一个独立的对话；可以整个服务器放行，也可以逐个频道放行（见[群聊](#group-chats)）。机器人的配置方法见其 README。

config.toml 中的账号（`[[channels.<channel>.accounts]]`）和 `[[bindings]]` 修改后无需重启即可生效：新增的账号可以立即接入；移除的账号，或修改了 `adapter_token_ref` 的账号，其适配器的会话会被关闭，于是适配器重新连接，被接入或被拒绝（见[配置](configuration.md)）。

Agent 只能通过 `[[bindings]]` 绑定给它的渠道账号发送消息。若账号设置为 `dm_policy = "allowlist"`（默认值），它只能给 `allow_from` 中的发送者或凭邀请码（见下文）放行的人发消息；若设置为 `dm_policy = "open"`，它可以给机器人在该平台上能触达的任何人发消息，因此 `open` 只应用于本就面向公众的机器人。在 `dm_policy = "allowlist"` 下，只有当某个群可以使用该机器人时（见[群聊](#group-chats)），它才能给这个群发消息；在 `open` 下，则可以发给机器人能触达的任何聊天，包括群。

**放行与连接。** 这是两件不同的事，所有者自己的账号需要的是后者：

- *放行*（`allow_from`、邀请码，或 `open` 账号上的任何人）：机器人会回复该发送者。无论对方是谁，兰亭都把他们视为 Agent 所有者以外的人。
- *连接*（关联到某个兰亭账号；见“连接聊天账号”）：机器人以该兰亭用户的身份回复他们；如果他们是 Agent 的所有者，则以所有者身份回复。

如果所有者自己的聊天应用账号只是被放行，那么在那里他会被当作别人：Agent 的 shell、文件和记忆工具需要等待他批准，而他只能在 Web 聊天中批准（见[他人对话中的工具](chats.md#tools-in-other-peoples-conversations)）；他在那里说的任何话都不会改变 Agent 的记忆；管理命令（`/model` 等）需要列入 `admins`，即便如此，需要等待所有者批准的调用（shell、文件、记忆、MCP）也只能在 Web 聊天中批准；这些聊天也不会与他的其他聊天一起被搜索，也不会列在 Web 聊天中。因此，即使机器人已经会回复你自己的账号，也请在 Agent 的设置页面（**chat apps** > **connect**）连接它：打开显示的链接，或给机器人发送 `/start <code>`（单独发送代码只能连接机器人尚未回复的账号；对已在回复的账号，代码会被转交给 Agent）。账号仍保持原先的放行状态。**chat apps** 区域只列出已连接的账号。`lanting access list` 显示通过 `allow_from` 或邀请放行的发送者，已连接的会在旁边标注 `linked="<name>"`（`open` 账号的发送者不会列出）。

<a id="chat-apps-from-the-dashboard"></a>
## 网关保存的聊天应用

除了 config.toml 中的账号，网关还会把运维者在仪表盘的**聊天应用**页面（见[在仪表盘上](#chat-apps-on-the-dashboard)）或通过管理 API（`/settings/chat-apps`）接入的聊天应用（仅限运维者）保存在自己的数据库中。两者并存，任何一方的修改都立即生效，无需重启：重新读取 config.toml 时，聊天应用保持不变；修改聊天应用时，config.toml 的账号也保持不变。

- **以 config.toml 为准。** config.toml 中有的账号归 config.toml 管。网关在同一渠道、同一 id 下保存的聊天应用会以 `shadowed: true` 列出，只要 config.toml 中还有这个账号，它就不会运行。对于 config.toml 的账号，通过这个 API 只能修改 `dm_policy` 和 `group_policy`，并像 Agent 页面那样写入 config.toml（见[谁能触达机器人](#who-can-reach-a-bot)）；其余设置请在 config.toml 中修改。若 `[[bindings]]` 中有某个聊天应用账号的条目，则以它为准，而不是聊天应用指定的 Agent。
- **聊天应用包含什么。** 一个 `telegram`、`lark`（Lark 或飞书，仅支持长连接）或 `discord` 账号；一个由 1 到 64 个小写字母、数字、`-` 和 `_` 组成的 id；它绑定的 Agent；与 config.toml 账号相同的策略（`dm_policy`、`allow_from`、`group_policy`、`allow_groups`、`admins`、`bot_username`）；以及平台的非机密设置（Lark：`app_id`，以及 `domain`：`lark`，即 open.larksuite.com 上的国际版，或 `feishu`，即 open.feishu.cn 上的飞书）。Lark 聊天应用必须指明 `domain` 才能创建，因为在其中一个上创建的应用，另一个并不认识：没有默认值。0.4.4 之前创建、没有 `domain` 的聊天应用照旧运行（其适配器按 `lark` 处理），直到设置为止；一旦设置，就不能再去掉。Agent 页面设置其策略的方式与 config.toml 的账号相同，只是写入数据库。
- **适配器令牌。** 由网关生成，保存为凭据 `channel:<kind>` / `<id>`（用 `LANTING_AGE_KEY` 加密；没有它就无法创建聊天应用），因此适配器的接入方式与 config.toml 的账号相同。只有明确要求时才显示令牌：在创建它的请求或 `POST .../token` 上加 `?show_token=true`，而且只在网关不运行该聊天应用的适配器时才显示；网关运行适配器时，它把令牌交给自己启动的适配器，不向任何人显示（409；见[网关运行的适配器](#adapters-the-gateway-runs)）。按需重新生成的令牌会结束旧令牌接入的会话，旧令牌随即被拒绝。它不会出现在凭据列表中（`GET /credentials`、`lanting credential list`），也不能在那里停用、删除或重新创建：只能由运维者在聊天应用的页面上操作。如果 config.toml 有同一 id 的账号，或者它的某个账号用这个凭据接入，这个令牌就归 config.toml：它会出现在凭据列表中，像其他凭据一样在那里修改。
- **平台机密**（Telegram 和 Discord 的 `bot_token`、Lark 的 `app_secret`）逐个设置，加密保存为 `channel-app:<kind>` / `<id>.<field>`。任何响应都不会返回它们，只会说明每一项是 `set` 还是 `missing`；它们不会出现在凭据列表中（`GET /credentials`、`lanting credential list`），也不能在那里创建或修改，并且永远不能用来接入适配器。网关会把它们连同设置一起发给以托管模式运行的该聊天应用的适配器：网关运行该适配器时，只发给它运行的那个实例；否则只经由回环或 TLS 连接发送（见[托管模式的适配器](#managed-adapters)）。以托管模式运行的适配器从网关取得它们，自己不保存配置文件；不以托管模式运行的适配器收不到它们，仍使用自己的配置文件。
- **当前版本不认识的策略**（由更新的版本写入）会让聊天应用无法运行；它会以 `unknown_policy: true` 和 `read_only: true` 列出，只能删除。
- **暂停**后，聊天应用不再运行：其适配器的会话被关闭并被拒绝接入，它的消息也不会被路由，直到恢复为止。删除后，它的适配器令牌和机密也一并删除，它放行的人（通过邀请或作为群）以及在它上面记下的信息（被拒绝的发送者、他们以前的 id、它所在群的帖子）也一并删除：之后以同一 id 重新创建的聊天应用，即使换了机器人或 Agent，也不会继承其中任何一项；如果创建时发现有遗留的这些数据，会先清除。config.toml 的某个账号正在使用的令牌会保留，config.toml 中同一 id 的账号放行的人也会保留。

| 请求 | 作用 |
|------|------|
| `GET /settings/chat-apps` | 聊天应用可选的类型及其设置和机密；config.toml 的账号（`source: "config"`、`read_only: true`）和聊天应用（`source: "dashboard"`），每一项都带有是否有适配器已连接（`connected`）、各机密是 `set` 还是 `missing`、`revision`、`paused`、`last_error` 和 `last_error_at`；对已连接的适配器，还有它是否以托管模式运行（`managed`）、它最近报告的平台状态（`adapter_state`），以及不给它发送机密的原因（`secrets_withheld`）；每个聊天应用还有 `unit`：网关运行其适配器所用的 systemd 单元（`unit`）、网关是否在运行它（`runs`）、systemd 报告的 `active_state`、`sub_state` 和 `restarts`、查看其日志的命令（`logs`）、网关上次启动或停止它失败时 systemctl 的输出（`error`），以及不运行它的原因和该怎么做（`cannot_run`：`reason`、`says`、`run`）。此外还有：每种类型在创建任何聊天应用之前，网关能否运行它的适配器（`adapters`：`kind`、`known`（systemd 没有回答时为 false），以及同上的 `cannot_run`，`not_installed` 时附带要运行的 `lanting channel install` 命令）；网关是否有 `LANTING_AGE_KEY`（`secrets_key`）；以及聊天应用可以绑定的 Agent，即网关的每个 Agent 及其所有者的名字（`agents`）。这些内容只向 systemd 询问一次，最多等 5 秒，各类型的状况最多每 30 秒问一次；到时它还没回答的，按它上次所说的给出 |
| `POST /settings/chat-apps` | 创建聊天应用：`channel`、`account_id`，以及按需提供的 `agent_id`、策略和 `settings`；返回 `{"chat_app"}`（201），给出 `?show_token=true` 时还带 `"adapter_token"`；若 config.toml 已有该账号或该聊天应用已存在，返回 409；网关运行该适配器时，`show_token=true` 也返回 409 |
| `GET /settings/chat-apps/{channel}/{id}` | 单个：config.toml 有该账号时返回它，否则返回聊天应用 |
| `PATCH /settings/chat-apps/{channel}/{id}` | 修改给出的字段；`settings` 会整体替换，`null` 清空 `agent_id` 或 `bot_username`；若给出 `revision`，基于旧版本读取所做的修改会被拒绝（409） |
| `POST .../pause`、`POST .../resume` | 停止或恢复运行 |
| `PUT .../secrets/{field}` | `{"value": "..."}`，替换原有的值；返回 `{"field", "state": "set", "revision"}` |
| `POST .../token` | 新的适配器令牌：返回 `{"chat_app"}`，给出 `?show_token=true` 时还带 `"adapter_token"`（网关运行该适配器时返回 409；网关会用新令牌重启它） |
| `DELETE /settings/chat-apps/{channel}/{id}` | 删除（204） |

被拒绝的请求（400 或 409）在 `error` 之外还返回 `refusal`：它的 `status`、英文的 `error`，以及 `reason`，其中 `kind` 说明原因，并附带客户端用自己的话说明所需的内容：`unknown_kind`（`kinds`）、`bad_id` 和 `id_too_long`（`max`）、`too_many` 和 `bad_listed`（`field`、`max`）、`bad_bot_username`（`max`）、`settings_not_object`、`secret_in_settings`、`unknown_setting`、`setting_not_text`（`field`）、`bad_setting`（`field`、`max`）、`not_a_choice`（`field`、`choices`）、`setting_missing`（`field`）、`bad_agent`、`no_agent`、`no_key`、`unknown_secret`（`secrets`）、`bad_secret`（`field`、`max`）；以及 409 的 `in_config`、`config_policies_only`、`config_uses_token`（`credential`）、`exists`、`unknown_policy`、`changed` 和 `token_not_shown`。`error` 的内容与之前相同。

每项修改都会记入审计：`chat_app.created`、`chat_app.updated`（附带修改了的字段名）、`chat_app.paused`、`chat_app.resumed`、`chat_app.secret.set`（附带字段）、`chat_app.token.regenerated` 和 `chat_app.deleted`；config.toml 的策略记为 `channel_account.policy.changed`。审计记录中从不包含机密。开启 `trust_header` 时，没有人是运维者：数据库中已有的聊天应用照常运行，但在关闭 `trust_header` 之前，没有人能在仪表盘上管理它们。

<a id="chat-apps-on-the-dashboard"></a>
### 在仪表盘上

运维者的**聊天应用**页面（`/chat-apps`）按类型（Telegram、Lark / 飞书、Discord）列出聊天应用，config.toml 的账号也在其中，只读。每个类型都会说明它的适配器是否已安装在服务器上；没有安装（或程序缺失、不是只有 root 能修改）时，给出要在服务器上运行的 `sudo lanting channel install <kind>`：仪表盘从不安装任何东西。一段简短的说明告诉你先要在平台上做什么，并链接到适配器自己的步骤：从 BotFather 获得的机器人；带机器人、使用长连接接收事件并订阅了 `im.message.receive_v1` 的 Lark 或飞书应用；机器人开启了“消息内容”意图（Message Content intent）的 Discord 应用。

每个聊天应用显示它的状况（已连接、正在连接、被平台拒绝、无法连接平台、正在启动、未运行、已暂停）、它以哪个 Agent 回复、Lark 应用是 Lark 还是飞书以及它的应用 ID、各个密钥是否已设置，以及谁能给它发消息。妨碍它工作的原因会连同该怎么做一起说明：密钥未设置；密钥未发送，因为网关没有 `LANTING_AGE_KEY`，或者适配器的连接既不是本机回环也不是 TLS；平台拒绝了它的凭证；查看适配器日志的命令；适配器不断退出或不以托管模式运行时，安装其最新版本的命令；适配器最近报告的错误（已去掉其中的机密）。

**添加**会打开一个表单：它的名称（即 id，之后不能修改）、Lark 应用是 Lark 还是飞书（不替运维者做选择）及其应用 ID、密钥、Agent，以及私聊和群组中谁能给它发消息；管理员和机器人用户名折叠在下面。表单在发送之前先做网关所做的检查，被拒绝时用仪表盘自己的话（英文或中文）说明原因。密钥只输入一次：页面此后不再显示它，**编辑**中显示为已设置，可用**替换**输入新的。**暂停**和**恢复**会停止和启动它的适配器；**删除**需要先输入它的名称。页面在可见期间，每次得到网关的回答 10 秒后再询问一次各聊天应用的状况。打开用来修改聊天应用的表单保留打开时的内容：如果此后别人修改了这个聊天应用，保存会被拒绝，**重新查看**会按它现在的样子重新载入表单（已输入的密钥会保留）。

<a id="adapters-the-gateway-runs"></a>
### 网关运行的适配器

以 root 身份、作为 systemd 单元 `lanting` 的主进程运行的网关（install.sh 就是这样安装的）会自己运行它保存的每个聊天应用的适配器：每个聊天应用一个进程，作为 systemd 模板单元的实例 `lanting-channel-<kind>@<id>.service` 运行，其中的 id 按 `systemd-escape` 的方式转义（`-` 写作 `\x2d`：`lanting-channel-lark@eu\x2dsales.service`）。每个实例以自己专属的用户运行（`DynamicUser=yes`），系统目录只读、看不到家目录、没有任何特权，两次运行之间需要保留的数据放在 `/var/lib/lanting-channel-<kind>/<id>`。

- **由 root 在命令行安装。** 模板单元 `lanting-channel-<kind>@.service` 和适配器的程序 `/usr/local/bin/lanting-channel-<kind>` 用 `sudo lanting channel install <kind>` 安装（见[安装适配器](#installing-an-adapter)；模板就是 `contrib/systemd/lanting-channel@.service`）。网关自己不安装任何东西。某个类型安装之前，它的聊天应用不会运行，并且每个都会说明：`unit.cannot_run.reason` 为 `not_installed`，要运行的命令在 `unit.cannot_run.run` 中。程序不存在，或者不是只有 root 能修改（它本身或所在目录可被他人写入）时，同样不会运行（`no_binary`、`binary_unsafe`），网关已在运行的该类型实例也会被停止：systemd 会运行别人放在那里的东西。实例因此被停止的每个聊天应用都会换一个新的适配器令牌（审计记为 `chat_app.token.regenerated`，带 `"by": "gateway"`），因为以它的身份运行过的东西可能留下了原来的令牌；在程序修好之前，该类型的聊天应用不论经由套接字还是 TCP 都接入不了（403）。类型安装之后，网关会在一分钟内或下一次修改时启动其聊天应用的适配器。
- **何时启动、重启和停止。** 网关在启动时、聊天应用每次变化时以及每分钟检查一次：为每个未暂停、未被 config.toml 遮蔽（`shadowed`）且策略可识别的聊天应用启动适配器；交给它的内容变化时（新的适配器令牌）重启它；聊天应用被暂停、删除或被遮蔽时停止它。应该运行却没有运行的实例（被手动停止、失败）会在下一次检查时重新启动：要停止适配器，请暂停聊天应用。适配器退出后 systemd 会重启它（`Restart=always`）：无法就地应用新 `settings` 的适配器会退出，新会话打开时会收到新的设置。这些实例不会随网关一起停止：网关停止期间，每个因连不上而退出的适配器每隔几秒就会被重新启动（`RestartSec=5`，不限次数），网关恢复后会启动其中已停止的实例。要连同兰亭一起全部停止：`sudo systemctl stop lanting 'lanting-channel-*@*'`。
- **接管聊天应用时换新的适配器令牌。** 网关每次重新写入某个实例的文件时（第一次运行该聊天应用的适配器、暂停之后、重启机器之后），都会先给这个聊天应用换一个新的适配器令牌（审计记为 `chat_app.token.regenerated`，带 `"by": "gateway"`），这样之前显示过或用过的令牌就再也接入不了。如果文件写不进去（比如 `/run` 满了），为它换的令牌会保留下来，下次重试时使用；第一次失败后等 5 秒重试，此后每次失败等待时间加倍，最长 5 分钟；在此期间聊天应用的 `unit.error` 会说明原因。
- **只动自己的单元。** 网关写了某个实例的文件（见下文），这个实例才归网关管。网关从不启动、重启或停止其他实例：某个聊天应用的单元实例如果没有这个文件就在运行，即由别人启动，网关不会碰它，并会说明（`cannot_run.reason` 为 `foreign`，并给出让网关接管所需的 `systemctl stop` 命令）；config.toml 账号的单元网关也一概不碰（它们的适配器用自己的单元和配置文件）。
- **网关写入的文件。** `/run/lanting/channels/<kind>/<id>.env`：属于 root，权限 0600，所在目录只有 root 可读；systemd 以 root 身份读取它，然后才以实例自己的用户启动适配器。其中有 `LANTING_MANAGED=1`、`LANTING_CHANNEL_ID`、`LANTING_ACCOUNT_ID`、`LANTING_GATEWAY_SOCKET`（`/run/lanting/channel.sock`）、`LANTING_GATEWAY`（网关的 `listen`，写成 `ws://` URL；`listen` 是通配地址时用回环地址）和 `LANTING_ADAPTER_TOKEN`；实例停止时文件被删除。其中没有任何平台机密：机密经由套接字发给适配器。`/run` 在开机时清空，网关启动时会重新写入这些文件。
- **套接字，且只让实例接入。** 网关在 `/run/lanting/channel.sock` 上提供与 `listen` 相同的渠道协议（`/api/v1/channel` 和 `/api/v1/channel/files`）。主机上任何人都可以连接它，但对网关运行其适配器的聊天应用，只有那个实例能接入，无论是否托管模式、走哪条路由：经由 TCP 的连接，或者经由套接字、来自其他任何进程（包括 root 的进程）的连接，都会被拒绝（403），因此别的东西无法从它手里抢走这个账号、读到它的聊天或冒充它发消息。从网关启动、尚未检查单元时起就是如此；该类型的程序不存在或不是只有 root 能修改时也是如此（这时谁都接入不了）；只有网关发现该类型未安装、或该实例由别人启动时才不再如此。检查连接时如果 systemd 没有回答该实例的状态，连接会被暂时拒绝（503）而不是禁止，网关最多每分钟记一次日志。网关如何认出这个实例，见[托管模式的适配器](#managed-adapters)。
- **不能访问主机的回环地址。** 模板中有 `IPAddressDeny=localhost`：适配器能访问它的平台和网关的套接字，但不能访问监听 `127.0.0.0/8` 或 `::1` 的程序，只有那里的 DNS 解析器所用的地址除外：`127.0.0.53` 和 `127.0.0.54`（systemd-resolved）、写入模板时 `/etc/resolv.conf` 中的其他回环地址，以及其中没有写任何服务器时的 `127.0.0.1`。systemd 按地址而不是端口放行，所以监听同一地址的其他程序也能访问到：解析器在 `127.0.0.1` 上时（dnsmasq、unbound），回环上的大多数程序都能访问，只有其余地址被拒绝。如果该单元的 drop-in、或对所有服务生效的 drop-in（`service.d`）中写有回环地址（`HTTPS_PROXY=http://127.0.0.1:7890`、自建的 Bot API 服务器）或 `EnvironmentFile=`，或者 `system.conf` 中写有回环地址（`DefaultEnvironment=`），模板就不写 `IPAddressDeny=`。`lanting channel install`、`update` 和 `lanting update` 会检查这些并重新写入模板：新增这样的 drop-in 或更换主机的解析器后，请运行 `sudo lanting channel update <kind>`。无论如何，管理 API 都不对适配器开放，config.toml 账户的适配器也一样（见[网关主机上信任谁](security.md#local-users)）。
- **日志。** `sudo journalctl -u 'lanting-channel-<kind>@<id>.service' -n 50`，即最后 50 行（聊天应用的 `unit.logs` 给出这条命令），以及同一单元的 `systemctl status`。网关启动、重启和停止了什么，记在它自己的日志里（`journalctl -u lanting`）。
- **不运行适配器的网关。** 不以 root 身份运行、或不作为单元 `lanting` 运行的网关不启动任何适配器，其聊天应用会说明（`not_root`、`not_systemd_unit`）。这时请自己以托管模式运行适配器，使用上面的环境变量（不含 `LANTING_GATEWAY_SOCKET`）和适配器令牌，令牌用 `POST .../token?show_token=true` 取得。

<a id="installing-an-adapter"></a>
### 安装适配器

网关拿着聊天应用的机密去运行的东西，由 root 在服务器上安装，而不是在仪表盘上安装，这样安装它的人是能先看清它是什么的人。类型有 `telegram`、`lark` 和 `discord`：

```bash
sudo lanting channel install telegram            # 最新发布版
sudo lanting channel install lark --version v0.4.0
sudo lanting channel install discord --file ./lanting-channel-discord-x86_64-unknown-linux-musl.tar.gz
sudo lanting channel update telegram             # 有更新的发布版就安装
sudo lanting channel remove telegram
```

- **它接受什么。** `amplimit/lanting-channel-<kind>` 的发布版：适合本机的 `lanting-channel-<kind>-<arch>-unknown-linux-musl.tar.gz`，以及它的 `.sha256` 和 minisign 签名 `.minisig`；或者用 `--file` 指定你带来的这样一个压缩包，如果有的话旁边放上这两个文件。压缩包必须与校验和一致，签名用兰亭自带的密钥验证，与[能力包](packs.md#installing-a-pack)相同。官方发布版必须用兰亭的发布密钥（id `5BCACC88FF8F6BBB`，0.4.4 起自带；适配器从托管模式起的发布版都用 minisign 签名）通过验证：验证不通过或者没有签名的一律拒绝，不论是否加 `--unsigned-ok`。验证不通过或者没有签名的文件，只有加上 `--unsigned-ok` 才会安装；永远不会装在一个验证通过的版本之上。签名来自兰亭信任的密钥却验证不通过的，永远不会安装。发布说明可以写明所需的兰亭版本（`Requires Lanting >= X.Y.Z`，按 `lanting update` 的方式读取）；需要更新兰亭的会被拒绝。它的程序必须能在本机运行，并以 `nobody` 身份输出 `lanting-channel-<kind> <version>`（`--version`），版本与发布版一致，而且必须支持托管模式：`--capabilities` 必须以 0 退出，并输出一个 `managed` 为 `1` 的 JSON 对象（`{"managed":1}`）。比托管模式更旧的适配器不认识 `--capabilities`；它会被网关启动，却永远拿不到设置，所以会被拒绝，并说明该怎么做。
- **它做什么。** 它先说明要安装什么（版本、来源、校验和、签名是否验证通过、会重启什么）并询问；`--yes` 表示同意。然后把程序放到 `/usr/local/bin/lanting-channel-<kind>`（属于 root，权限 0755，一次重命名完成；原来的保留为 `lanting-channel-<kind>.old`），把兰亭自带的模板单元（编译在 `lanting` 里，所以随兰亭的发布版而来，不来自任何别的地方）写为 `/usr/local/lib/systemd/system/lanting-channel-<kind>@.service`，让 systemd 重新读取（`systemctl daemon-reload`），并把安装的内容记录在 `/etc/lanting/channels/<kind>.toml`（版本、发布版或文件、压缩包的 sha256、签名）。网关会在一分钟内启动该类型聊天应用的适配器。对模板的本地修改请写在 drop-in 里（`systemctl edit lanting-channel-<kind>@`）：模板变化时会被覆盖。
- **它重启什么。** `update` 只在最新发布版比已安装的新时才安装它（用 `--version` 或 `--file` 时安装指定的那个）；没有更新的版本时，它把模板更新为当前兰亭自带的版本。之后，运行这个程序且处于 active 状态的每个单元都会被重启并观察，方式与 `lanting update` 观察适配器相同：网关运行的该类型实例（文件在 `/run/lanting/channels/<kind>/` 中的那些），以及 config.toml 的账号运行同一个程序的单元（按 `lanting update` 的方式查找）；别人启动的实例从不重启。正在启动的单元（例如适配器退出后 systemd 正在重新启动它）不会被重启：它会在新程序上启动。网关的单元不处于 active 状态时，它的实例也不会被重启：没有网关它们无法运行，每个实例再次启动时都会用上新程序。实例以状态 75 退出（托管模式的适配器以此要求重新启动），或者在观察期间被网关重启的，会继续观察它的下一次运行，最多两次。在新程序上起不来的，会恢复原来的程序和模板，并在其上重新启动。
- **删除。** 网关数据库中还有该类型未暂停的聊天应用时（会列出它们：请先暂停或删除），网关还在运行它的实例时，或者另有单元（config.toml 的账号的单元）在运行这个程序时，`remove` 会被拒绝。否则它删除模板，让 systemd 重新读取单元，再删除程序、之前保留的那份和记录。该类型已暂停的聊天应用保持不变；恢复后会显示适配器未安装。
- **与 `lanting update` 一起。** `sudo lanting update` 在更新网关之后，用同样的步骤把这样安装的每个类型更新到该类型的最新发布版（见[升级](install.md#upgrading)）；验证不通过的官方发布版不会安装，表格中会注明原因；从文件安装的，留给 `lanting channel update --file`。如果它装上了新的兰亭发布版，由新的 `lanting` 更新模板。
- **一次一个。** `lanting channel` 持有 `lanting update` 持有的锁（程序旁边的 `.lanting-update.flock`），因为两者都会替换适配器的程序；被挡住的一方会说明是哪个命令持有它。

<a id="managed-adapters"></a>
### 托管模式的适配器

以托管模式运行的适配器没有自己的配置文件：网关通过渠道 WebSocket 把聊天应用的设置和机密发给它，它则告诉网关自己在平台一侧的状态。本节面向适配器作者；不要求托管模式的适配器照旧工作，不会收到任何新内容。托管模式只适用于网关保存的聊天应用：config.toml 的账号仍由其适配器自己的配置文件管理，为这类账号要求托管模式的升级请求会被拒绝（409）。

**升级请求。** `GET /api/v1/channel?channel=<kind>&account=<id>&managed=true`，带 `X-Adapter-Token`，与其他适配器的接入方式相同（也可以同时给出 `since` 和 `writing=true`）。

**由网关启动的适配器**不带任何参数：`LANTING_MANAGED=1` 时以托管模式运行，从 `LANTING_CHANNEL_ID`、`LANTING_ACCOUNT_ID` 和 `LANTING_ADAPTER_TOKEN` 读取渠道、账号和适配器令牌，并经由 Unix 套接字 `LANTING_GATEWAY_SOCKET` 连接（同样的 HTTP 升级请求，`Host` 随意；文件也经由它发往 `/api/v1/channel/files`）。`LANTING_GATEWAY` 是网关的 TCP 地址，网关运行的适配器经由它连接会被拒绝（403）。两次运行之间需要保留的数据放在 systemd 设置的 `STATE_DIRECTORY` 中。

**网关依次发送：**

1. `commands`，与发给所有适配器的相同。
2. 紧接着发送 `settings`：

   ```json
   {"kind": "settings", "account_id": "sales", "revision": 7,
    "settings": {"app_id": "cli_a1", "domain": "feishu"},
    "secrets": {"app_secret": "..."}}
   ```

   `settings` 是平台的非机密字段，`secrets` 是其中已设置的机密（Telegram 和 Discord：`bot_token`；Lark：`app_secret`），按字段名给出。`revision` 是读取这些设置时聊天应用的版本号：之后发送的每一个 `settings` 版本号都更大，但不一定逐一递增。不发送机密时，省略 `secrets`，并用 `withheld` 说明原因（见下文）。
3. 发给所有适配器的内容：`since` 之后的重放、回复，以及要求时的 `writing`。

每当聊天应用的设置或某个机密发生变化，网关都会在同一会话中再次发送 `settings`；修改谁能使用机器人则不会触发。适配器随后用收到的内容重新启动其平台一侧，WebSocket 保持不断：修改机密不会结束会话，因为适配器令牌没有变（重新生成适配器令牌才会结束会话）。适配器以最近收到的 `settings` 运行；若某个 `settings` 的 `revision` 不大于它当前运行的版本号，可以忽略。`settings` 既不编号也不重放：每个会话在打开时都会收到当时的设置。机密被扣下的会话，在只有机密变化时不会再收到 `settings`，因为发给它的内容没有变。

**适配器发送：** 每当其平台一侧的状态变化时，发送 `status`：

```json
{"kind": "status", "account_id": "sales", "state": "auth_failed",
 "error": "Lark refused the app's id or secret", "revision": 7}
```

`state` 取 `connecting`、`connected`、`auth_failed`（平台拒绝了收到的设置或机密）或 `failed`（其他使它连不上平台的原因：缺少某项设置或机密、平台无法访问）；对后两者，`error` 以运维者能读懂的方式说明出了什么问题。`error` 里绝不能出现机密，也不能出现适配器用机密换来的令牌（Lark 的 tenant access token、bearer token）：网关会去掉它认得出的部分，但不可能认得平台发出的每一种令牌。`revision` 是适配器当前运行的 `settings` 的版本号：如果某个 `status` 的 `revision` 小于网关最近一次发给该会话的 `settings` 的版本号，它说的是适配器已经不再使用的设置，会被丢弃，这样还在应用旧设置的适配器就不会覆盖新设置下显示的状态；每个 `status` 都应带上它。`auth_failed` 和 `failed` 会保存为聊天应用的 `last_error`（`<state>: <error>`，合并为一行，最多 500 个字符），并记下 `last_error_at`；`connected` 会清除它们；`connecting` 两者都不改变。网关只读取 `error` 的前 4 KiB，并把以下内容替换为 `[secret]`：聊天应用的机密、适配器令牌，以及之前发给该会话的每一个机密，无论是原样、百分号编码还是 base64 形式（单独编码，或与其他内容一起编码，如 `id:secret`）；看起来像 bearer token、Basic 凭据、Telegram 机器人令牌或 Lark tenant access token 的内容；以及出现在错误末尾、至少 8 个字符的机密开头（错误被截断时就会这样）。与上一个 `status` 内容相同的 `status` 在读取任何数据之前就被丢弃；`last_error` 每秒最多写入一次：更早到来的会在这一秒过去后写入，只写其中最后一个，即使适配器在此之前已经断开或重新连接。已连接适配器的最近状态显示为 `adapter_state`。不以托管模式运行的适配器发来的 `status` 同样会被接收；旧版网关会把它当作不认识的帧丢弃。

**机密只发给适配器的实例，或者只经由回环或 TLS 发送。**

- **网关运行该适配器时**，只有它的实例能接入（见[网关运行的适配器](#adapters-the-gateway-runs)），所以机密也只发给它。网关通过经由其套接字的连接认出实例：内核会告诉网关是哪个进程连接的（`SO_PEERCRED`，在 Linux 6.5 及以上还用 `SO_PEERPIDFD` 给出该进程的 pidfd），这个进程必须位于 systemd 运行 `lanting-channel-<kind>@<id>.service` 所用的 cgroup（或其下级）中（这个 cgroup 用的是网关上次检查时 systemd 给出的；只有进程不在其中时，网关才会再问一次 systemd，最多等 5 秒），并且仍属于连接时的那个用户；该类型的程序必须仍然只有 root 能修改；有 pidfd 时，读完它的 `/proc` 之后这个进程必须仍然存在，这样读到的才是它自己的，而不是此后拿到同一进程号的别的进程的。经由 TCP 则一律拒绝：本机上的转发程序可能让网络连接看起来像回环连接（见下文）。

其他情况下（网关不运行该适配器：网关不是 root、不是单元 `lanting`，或该类型未安装），网关本身提供的是明文 HTTP，因此只有在适配器与网关之间没有人能读到时，才会经由 TCP 发送机密：

- 连接来自本机回环地址（`127.0.0.0/8`、`::1`），且没有经过代理转发（不带 `Forwarded`、`X-Forwarded-For`、`X-Forwarded-Host`、`X-Forwarded-Proto`、`X-Real-IP` 中的任何一个）；或者
- 由网关信任的代理转发，且其 `X-Forwarded-Proto` 对每一跳都是 `https`（或 `wss`）。受信任的代理与可以声明客户端身份的代理相同：开启 `trust_header` 时为 `trust_header.allowed_proxies`，否则为本机回环地址。请把适配器放在网关所在主机上一个终结 TLS 的代理之后，或者把它运行在网关所在主机上。代理必须自己设置 `X-Forwarded-Proto`，覆盖请求带来的值，绝不能原样转发：nginx 写 `proxy_set_header X-Forwarded-Proto $scheme;`（[部署](deploy.md)和[账号](accounts.md#accounts)里的示例都这样做了）；Caddy 的 `reverse_proxy` 会自己设置它。没有这一行的 nginx 会原样转发客户端（或它前面的 CDN）写的值：如果 CDN 用明文 HTTP 连接源站却写上 `https`，机密就会以明文发送。

否则，`settings` 不带机密发送，并用 `withheld` 说明原因；网关会记录日志，把原因保存为聊天应用的 `last_error`（`secrets withheld: ...`），并在该适配器保持连接期间显示为 `secrets_withheld`。没有设置 `LANTING_AGE_KEY` 的网关同样不发送机密。机密不会写入网关日志或审计日志，API 也不会返回它们。

**本机上的转发程序会让网络连接看起来像回环连接。** 从回环地址到达网关、且不带转发请求头的连接，会被当作在本机发起。主机上任何把网络上的 TCP 连接转到网关端口、又不加上这些请求头的程序（nginx 的 `stream` 块、`socat`、LXD 的 proxy 设备、开启 `GatewayPorts` 的 `ssh -R`），都会让来自任何地方的明文连接看起来像来自回环地址，机密就会经由它以明文发送。不要对网关的端口运行这样的转发程序；从别处访问网关，只能经过一个终结 TLS、并按上面的方式设置请求头的 HTTP 代理。这只关系到网关不运行的适配器：网关运行的适配器只经由它的套接字收到机密。

<a id="chat-commands"></a>
## 聊天命令

只包含命令的消息由网关或 Agent 回复，永远不会到达模型，在渠道对话和 Dashboard 聊天中都是如此（在 Dashboard 中输入 `/` 会列出所有命令）。`/name@botname` 的形式同样有效；未知命令，或带了它不接受的参数的命令，会收到一条简短的回复加以说明。

| 命令 | 作用 |
|---------|------|
| `/new`（`/reset`、`/clear`） | 开启新聊天；之前的聊天会保留 |
| `/stop` | 停止正在生成的回复 |
| `/retry` | 重新回复最后一条消息 |
| `/undo` | 撤回最后一条消息及其回复；它们仍作为一个版本保存 |
| `/status` | 显示 Agent、该聊天的模型和思考设置、聊天标题和长度、等待中的回复 |
| `/model [name\|number\|default]` | 列出 Agent 可用的模型，或为此聊天单独设置模型；`/new` 会恢复为 Agent 的模型 |
| `/think [off\|on\|level\|tokens\|default]` | 显示或设置此聊天模型的思考程度，范围以其 `thinking` 提供的为准 |
| `/agent_model [name\|number\|default]` | 设置 Agent 的模型，与其设置页面的作用相同，适用于所有未单独设置模型的聊天 |
| `/usage [days]` | 按模型统计 Agent 的模型调用次数和 token（默认 30 天） |
| `/approve [always] [id]`、`/deny [id]` | 答复此对话中等待批准的步骤：指定请求 id 的那一个，否则为等待最久的那一个 |
| `/allow <sender>`、`/allow group <id>` | Agent 的所有者在与机器人的已连接私聊中，放行被机器人拒绝的某人或某个群（见[谁能触达机器人](#who-can-reach-a-bot)） |
| `/disconnect` | 在聊天应用中，解除此账号与兰亭账号的关联（见[连接聊天账号](#connecting-a-chat-account)） |
| `/whoami` | 网关认为你是谁，以及你能否使用管理命令 |
| `/help`（`/commands`） | 列出所有命令 |

`/model`、`/think`、`/agent_model`、`/usage`、`/approve` 和 `/deny` 会消耗 Agent 所有者的凭据或放行某个步骤，因此只有管理员可以使用：在 Dashboard 中是 Agent 的所有者；在渠道中，是已将该聊天账号连接到自己兰亭账号的 Agent 所有者（见[连接聊天账号](#connecting-a-chat-account)），以及账号 `admins` 中列出的发送者（默认没有）：

```toml
[[channels.telegram.accounts]]
id = "acme-bot"
allow_from = ["tg:123456789", "tg:987654321"]
admins = ["tg:123456789"]
```

在其适配器能显示按钮的聊天应用中（Telegram、Discord），当该聊天中的人有权决定时，提示某个步骤等待批准的消息会带有 **Approve**、**Approve for this chat** 和 **Deny** 按钮：点击会针对该请求发送 `/approve <id>`、`/approve always <id>` 或 `/deny <id>`，效果与手动输入相同，检查也相同；点击其中一个按钮后，机器人会移除消息上的按钮。如果请求在此期间已被决定（在 Web 聊天中，或通过另一次点击），会回复说明它已被决定。不支持按钮的适配器只显示文字，其中说明了如何用命令作答。

知道命令列表的 Telegram 适配器会在连接时将其设置为机器人的命令菜单（`setMyCommands`），这样在 Telegram 中输入 `/` 就会显示这些命令。Discord 适配器会将它们设置为机器人的斜杠命令，对于名称之后需要参数的命令，会带有一个 `text` 选项。

<a id="invite-codes"></a>
## 邀请码

运维者无需把每个团队成员都加入 `allow_from`，而可以为 `allowlist` 账号发放一次性邀请码：

```sh
lanting invite create --channel telegram --account acme-bot           # 24 小时后过期
lanting invite create --channel telegram --account acme-bot --expires 2h
```

该命令只会打印一次邀请码，例如 `7K3M-QX9P-2HWD-RT4B`。请通过你信任的渠道把它发给对方（你发放邀请码的方式本身就是对对方身份的担保）。对方在私聊中把邀请码发给机器人，或打开 `https://t.me/<bot>?start=<code>`（它会发送 `/start <code>`）；大小写、短横线和空格均不影响。随后网关会把对方的发送者 id 加入该账号的允许列表，将邀请码标记为已使用，记录一条 `channel_access.granted` 审计条目，并回复一条简短的欢迎语。邀请码本身不会传给 Agent。对方之后的消息会像 `allow_from` 中的任何人一样到达 Agent。

- 每个邀请码只能使用一次，只对创建它时指定的渠道和账号有效，并在 `--expires` 之后过期（默认 24h，最长 30d）。兰亭只保存其 SHA-256 哈希。
- 错误、已使用、已过期或已撤销的邀请码得到的回复都相同（“That pairing code is not valid or has expired.”），因此发送者无法分辨是哪种情况。每个发送者在每个账号上每 15 分钟有 5 次尝试机会；超出后，任何邀请码（包括有效的）都会得到“Too many tries”的回复，直到这 15 分钟结束。失败的尝试会记录日志。
- 在 `dm_policy = "open"` 的账号上，所有人本来就已被放行，因此邀请码会作为普通消息传给 Agent。
- 邀请码只是放行发送者，并不会把他们连接到兰亭账号。对于运维者或 Agent 所有者自己的聊天应用账号，请改用 **chat apps** > **connect**（见“连接聊天账号”）；如果账号已被放行，也请同样执行连接。

尚未配对的发送者会收到回复，但其消息永远不会到达 Agent：`/start` 会收到一条要求提供配对码的欢迎语，`/help` 会说明如何配对，其他任何消息则收到“Not paired yet. Send your pairing code, or /help.”。每条消息都会得到回复，但每个发送者每分钟最多 3 条（每个账号同时最多针对 10,000 个发送者），因此陌生人无法让机器人发送更多消息。命令不区分大小写，带不带 `@botname` 均可识别。这些文本可以按账号设置，以便机器人使用其他语言；省略或留空的文本保持默认值，更改无需重启即可生效：

```toml
[channel_texts.telegram.acme-bot]
welcome      = "你好！使用前请先配对：发送你拿到的配对码。"
unpaired     = "还没有配对。请发送配对码，或发送 /help。"
invalid_code = "配对码无效或已过期。"
help         = "这个机器人只回复已配对的人。请发送管理员给你的配对码。"
paired       = "配对成功，现在可以聊天了。"
too_many_tries = "尝试次数太多，请几分钟后再发送配对码。"
```

每条文本最多截取 2000 个字符；对于配置中未声明的账号的文本，网关会发出警告。

Agent 的所有者也可以在其设置页面完成同样的操作（见[谁能触达机器人](#who-can-reach-a-bot)）。运维者使用与 `lanting user` 相同的直接操作数据库的命令来管理邀请和已放行的发送者（无需重启网关）：

```sh
lanting invite list [--channel telegram] [--account acme-bot]   # 每个邀请的状态；邀请码不会再次显示
lanting invite revoke <invite-id>                               # 撤销一个未使用的邀请
lanting access list [--channel telegram] [--account acme-bot]   # allow_from 条目和受邀发送者
lanting access revoke --channel telegram --account acme-bot tg:123456789
lanting access revoke --all --account acme-bot [--channel telegram]   # 该账号的所有受邀发送者
```

`access revoke` 从该发送者的下一条消息起生效，Agent 也无法再给对方发消息。`allow_from` 中的条目只能在配置文件中删除；如果被移除的发送者仍列在那里，`access revoke` 会发出警告。

受邀发送者按账号保存，不受配置编辑的影响。如果某个账号被删除或改为 `open`，其授权不再生效但会保留，当该账号恢复为 `allowlist` 时重新生效。网关会在启动时对此类授权发出警告，`access list` 也会标注它们；可用 `lanting access revoke --all` 清除。

<a id="group-chats"></a>
## 群聊

机器人可以在其平台的群中使用（Telegram 的群组和超级群组，不包括广播频道；Discord 服务器的频道及其帖子；Lark 的群及其话题），按账号设置：

```toml
[[channels.telegram.accounts]]
id = "acme-bot"
group_policy = "allowlist"           # "off"（默认）、"allowlist" 或 "open"
allow_groups = ["tg:-1001234567890"] # 配合 "allowlist" 使用
```

- `off`：不使用群消息。向机器人发话的群会被告知机器人暂未在群中启用，该群会作为被拒绝的群列给所有者看，所有者也会在其已连接的私聊中被告知该机器人的群功能已关闭以及在哪里开启（没有按钮，因为此时放行该群不会产生任何效果）。
- `allowlist`：`allow_groups` 中的群，以及 Agent 所有者放行的群（见“谁能触达机器人”），可以使用它。未被放行的群向机器人发话时，会被告知尚未放行，该群会作为被拒绝的群列给所有者看，所有者也会在其已连接的私聊中收到通知，并附带 **Allow the group** 按钮（`/allow group <id>`）。在这类群中未向机器人发话的消息不会被保留。
- `open`：机器人被加入的所有群。当账号为 `open` 时，Agent 可以向它曾被使用过的群发送消息。

被放行的群让其成员可以在该群中使用机器人，且仅限于该群：这并不会让他们获准进行私聊。

**每个群一个对话。** 群中所有人共享一个对话，该对话有自己的聊天（`/new` 会为所有人开启一个新聊天；`/retry` 只在私聊中有效，因为最后一条消息可能是别人发的）。回复会以回复所答消息的形式发到群里。Agent 收到的每条消息都会注明作者：平台显示的名称（加引号）和其发送者 id；如果是 Agent 所有者的已连接账号，还会注明“your owner”。成员写的看起来像这些标签的行会被加上引号。

**服务器与帖子。** 如果某个平台的群属于一个更大的群体（Discord：服务器中的频道），平台会说明这一点，并且可以整个服务器放行：所有者收到的频道被拒通知会提供 **Allow the whole server** 和 **Allow this channel**，`allow_groups` 和 `/allow group` 也都接受这两种 id。只要频道本身或其所在服务器被放行，该频道就可以使用机器人；放行服务器即放行其全部内容，包括之后创建的频道，对其中所有人有效。频道中的帖子是一个独立的对话，有自己的聊天，回复会发到帖子中；对未放行频道的答复会发到频道中，除非该帖子此前已被放行。Agent 只能向它见过、且本身或其服务器可以使用机器人的频道和帖子发送消息；服务器本身不是可以发送消息的目标（网关会拒绝它知道的服务器，适配器会拒绝任何服务器）。Agent 会被告知消息所在的服务器、频道和帖子。

**何时回复。** Agent 会回复向机器人发话的消息：提及它的消息（`@acme_bot`）、回复它的某条消息，或者是命令。其他消息不会被回复。网关会为每个群保留其中最近的 30 条（每条 500 个字符，仅保存在内存中），并在下一条向 Agent 发话的消息中一并提供给它，作为自上次向它发话以来的对话内容。

**Telegram 的隐私模式。** 它默认开启，并在机器人被加入某个群时就为该群固定下来。开启期间，Telegram 在群中只会把以下内容交给机器人：服务消息（成员加入和离开、置顶、新标题）、发给它的命令（`/help@acme_bot`，或者在它是最后一个在群里发言的机器人时的 `/help`）、对它的消息以及对发给它的消息的回复，以及通过它发送的消息：不是回复的提及永远不会到达它。可以通过 BotFather 关闭隐私模式（`/setprivacy`，Disable），然后把机器人从每个群中移除再重新加入，因为只有这样才能让更改对该群生效；已放行的群仍保持放行。作为群管理员的机器人无论如何都能看到所有消息。在适配器能够得知的情况下，它会针对每个群说明机器人能否看到其中的所有消息：依据机器人被加入时的模式、它是否为该群管理员，或者某条只有这类机器人才能收到的消息。如果无法得知，或者网关不知道（例如重启后，直到该群再次发言），群的欢迎语会请成员回复机器人或给它发送命令（如 `/help@acme_bot`），并且只在确知提及能到达机器人时才提到提及的方式。如果确知提及无法到达，放行该群的所有者会被告知如何关闭隐私模式，Agent 的设置页面也会在已放行的群中标注该群（`allow_groups` 中的群除外，它们只以 id 列出）。

**哪些消息能到达机器人。** 适配器可以说明，在群中哪些发给机器人的消息能到达它：提及它的消息、对它某条消息的回复，或者命令。没有读取全部群消息权限的 Lark 机器人，只能收到提及它的消息。此时群的欢迎语只会提到这些方式，放行该群的所有者会被告知只有这些消息能到达机器人，并被告知其适配器的 README 说明了如何让它看到所有消息。适配器没有说明时（Telegram 和 Discord 适配器都不说明），相关文字与上文相同。

**谁是谁。** 一条消息是否来自所有者是逐条判断的。Agent 在群中说的话整个群都能看到，其他成员的发言也会进入所有者的轮次，因此所有者在群里的已连接账号不会被当作在私聊中对待。所有者的轮次不会得到记忆中私有的任何内容：没有私有事实，没有近期事件，也不会提示主动保存他说的话（但有它掌握的公开事实，每个聊天都是如此）；所有者要求 Agent 保存的内容会被保存为私有，且不会建议将其公开，不过 Agent 只是重复一遍的事实仍保持原有可见性。[他人对话中的工具](chats.md#tools-in-other-peoples-conversations)下表中列出的工具会像对群里任何人一样等待所有者的批准，询问会发到他与同一机器人的私聊和 Web 聊天中，并且请求会注明是他在群里提出的，在那里选择总是允许即对群里所有人允许（对于执行类工具，仅限那个完全相同的调用）；所有者要求 Agent 保存或遗忘的内容则无需询问直接执行。读取类工具和子 Agent 返回的内容不会保存在回复的步骤中供之后的轮次使用，群的摘要也永远不会把事实保存到记忆中。其他所有人都是所有者以外的人（见[他人对话中的工具](chats.md#tools-in-other-peoples-conversations)）：他们的调用需要等待所有者，询问会发到所有者与同一机器人的私聊和 Web 聊天中，绝不会发到群里；群会被告知 Agent 正在征询其所有者，所有者会看到该成员写了什么。“Always allow there”对该群生效。在群里，`/approve` 和 `/deny` 需要提供步骤的 id，因此所有者只能决定自己看到过的步骤。群的聊天不属于所有者本人：它们不会与所有者的聊天一起被搜索，在那里安排的任务也不属于所有者。

<a id="who-can-reach-a-bot"></a>
## 谁能触达机器人

Agent 的设置页面无需 CLI 即可管理其机器人（**谁能联系到机器人**，仅所有者可用；`GET /agents/{id}/channel-access`）。对于绑定到该 Agent 的每个账号，它可以设置谁能在私聊中给它发消息（`dm_policy`：已放行的人，或任何人），以及在群中的规则（`group_policy`：关闭、已放行的群，或它被加入的任何群）。对 config.toml 中账号的更改会写入它在 config.toml 中的 `[[channels.<channel>.accounts]]` 表，保留文件的其余部分（包括注释）；对网关保存的聊天应用的更改（见[网关保存的聊天应用](#chat-apps-from-the-dashboard)）会写入数据库。两者都立即生效，无需重启（`PUT .../channel-access/policy`，以 `channel_account.policy.changed` 记入审计日志，并附带原值）。写入的内容必须能被加载：如果 config.toml 以其他方式（内联表）定义该账号，或者存在网关无法加载的手动编辑，则文件保持原样、不做任何更改，页面会说明原因。将机器人向任何人开放之前会先确认。启用 `trust_header` 时，这里不能修改这些设置：config.toml 的账号在 config.toml 中修改，网关保存的聊天应用在关闭 `trust_header` 之前无法修改。开启群功能后，所有者会再次收到关闭期间被拒绝的群的通知；群功能关闭时无法放行群。该页面列出：

- `allow_from` 中的发送者（只能在 config.toml 中修改）；
- 通过邀请码或连接码、或由所有者放行的发送者，以及每个人是否已连接到兰亭账号（所有者自己的账号会被标注）。**remove** 会从其下一条消息起收回其访问权限（`DELETE .../channel-access/senders`）；所有者自己的已连接账号在连接期间始终保持放行。
- 为它创建的邀请码。**make an invite code**（1 小时到 30 天）只显示一次邀请码，在已知机器人用户名时还会附带一个 `t.me` 链接；未使用的邀请码可以撤销。连接码属于各自用户本人，不会列出。
- 可以使用它的群：`allow_groups` 中的群、所有者放行的群（**remove**），以及在 `open` 下它曾被使用过的群（群功能为 `off` 时不使用任何群，但已放行的群会保留，待开启后使用）。整个放行的服务器会标注为服务器，被放行的频道会注明其所属服务器；服务器中的频道按其适配器最近一次报告的名称显示，无论之后是否改过名，也无论它和它的服务器谁先被放行；
- 它最近拒绝的发送者和群，群以其标题显示，服务器中的频道会附带其服务器，**放行整个服务器**会放行该服务器及其中的所有频道：显示是谁、大约多少次（按得到回复的次数计，每分钟最多 3 次）、最后一次的时间，以及最后所说内容的开头，其中看起来像配对码的部分会被略去。**let in** 放行他们（`POST .../channel-access/senders`），**dismiss** 则将其遗忘。每个账号保留最近发言的 100 个，保留 30 天。通过其他方式已放行的人（`allow_from`、邀请码、所有者的已连接账号）发送无效代码时不会被列出。

也可以按 id 放行发送者。

当被机器人拒绝的人发来消息，且 Agent 的所有者已在该渠道上连接了自己的账号时，所有者会在其与同一机器人的私聊中收到通知（Telegram 只有在所有者已启动该机器人时才会送达）：以纯文本显示是谁发了什么，并附带一个 **Allow** 按钮，点击会发送 `/allow <sender>`。每个发送者每天只通知一次，每个账号每小时最多通知 5 个发送者。同一页面上的设置可以关闭此功能（`config.notify_unpaired = false`）。只有 Agent 的所有者可以使用 `/allow`；它会把发送者放行到所有者发送该命令的那个机器人。它只放行该机器人见过、拒绝过或放行过的 id：群或服务器的 id 作为群放行，带不带 `group` 一词均可；发送者的 id 作为发送者放行（对发送者 id 使用 `/allow group` 会被拒绝）。对于它没见过的 id，会回复说明，且不放行任何人；被拒绝者在最后一次发言后保留 30 天（每个机器人最近的 100 个），因此对于较早的通知，请让对方再给机器人发一次消息。

被放行的发送者会被告知现在可以对话了。放行、移除以及创建或撤销代码分别以 `channel_access.granted`（附带 `"by": "owner"`）、`channel_access.revoked`、`channel_invite.created` 和 `channel_invite.revoked` 记入审计日志。

<a id="connecting-a-chat-account"></a>
## 连接聊天账号

兰亭用户可以自行把自己的 Telegram 账号（或其他聊天应用的账号）连接到自己的兰亭账号，无需运维者参与。Agent 的所有者应当连接自己用来与其机器人对话的账号：在此之前，机器人会把该账号当作别人来回复（见“放行与连接”）。在 Agent 的设置页面上，**chat apps** > **connect** 会为该 Agent 绑定的每个渠道账号生成一个配对码；配对码只能使用一次，有效期 10 分钟。用户把它发给机器人，或打开旁边显示的链接（它会发送 `/start <code>`）。随后网关会像处理邀请一样放行该发送者，把该发送者关联到生成配对码的兰亭用户，并回复“Connected to 兰亭 account <name>.”。

- 拥有该 Agent 的已关联发送者无需列入 `admins` 即可使用管理命令（`/model`、`/approve` 等）；`admins` 保留给没有兰亭账号的人使用。
- 已关联的发送者无需另一个配对码，即可给同一用户所有 Agent 的机器人发消息。
- 一个发送者只属于一个用户，一个用户在每个渠道上只有一个发送者：再次关联会替换之前的关联，之前的发送者会失去该用户的配对码所赋予的权限。为已关联到其他用户的发送者生成的配对码会被拒绝（“already connected to another 兰亭 account”）：用户需先给机器人发送 `/disconnect`，无论关联到谁，都会解除该关联（运维者可用 `lanting access unlink --channel telegram tg:123` 达到同样效果）。已经能给机器人发消息的发送者，同样通过该链接（`/start <code>`）进行关联；以这种方式发送的普通邀请码会留给其对应的人。
- 关联可以在任一 Agent 设置页面的 **chat apps** 下列出和删除（`GET` 和 `DELETE /me/channel-links`）。断开连接会收回该用户的配对码赋予该发送者的访问权限；通过其他方式获得的放行（`allow_from`、邀请码）保持不变。
- 绑定到多个 Agent（`[[bindings]]`）的账号会把消息发给第一个 Agent；只有该 Agent 的所有者能为其生成配对码。
- 关联是按渠道进行的，因此适配器的发送者 id 必须在该渠道的每个账号上都对应同一个人，Telegram 的用户 id 就是如此。在 Lark 上，发送者是其 `union_id`，它在同一租户的所有自建应用中都对应同一个人（早先的 Lark 适配器给的是按应用区分的 `open_id`）。每条消息都会注明其发送者之前使用的 id，网关会为该账号记下它（以 `channel_sender.alias_noted` 记入审计日志），并保留旧 id 名下已有的内容：旧 id 的放行对新 id 同样有效，反之亦然（Agent 可以给其中任一个发消息），因此旧 id 的聊天、定时任务和正在发送中的回复仍能到达这个人；`allow_from` 或 `admins` 中的旧 id 仍然匹配，网关日志会提示把它替换掉。只有关联会转移到新 id，因为一个用户在每个渠道上只有一个发送者；而且只有当消息所经由的账号认识这个旧 id 时（放行过或拒绝过它，或它在那里用过配对码）才会转移：一个账号无法夺取另一个账号的发送者的关联。每个账号为每个发送者最多保留 4 个旧 id，即最新的几个以及关联被转移的那个。这里信任的是该账号的适配器：令牌泄露的适配器可以把这样的 id 声明为它选定的某个 id 的旧 id，后者随即在该渠道的每个账号上都成为那个人（见[安全模型](security.md#security-model)）。如果新 id 已有关联，则保留它，删除旧 id 的关联。两种情况都以 `channel_link.moved` 记入审计日志，若有关联被删除，还会附带双方的用户。关联转移后，旧 id 的聊天会与新 id 的聊天一起列在 **in chat apps** 下。0.2.17 之前的网关不接受新 id，适配器会给它发送旧 id。回退：重新给出旧 id 的适配器会在原处找到它们的放行和聊天，但已转移的关联在新 id 名下，因此需要重新连接；0.2.17 之前的网关无法打开本版本迁移过的数据库，因此回退到这样的网关意味着要使用更新前所做的备份（`lanting restore`），其中没有新 id，而继续给出新 id 的适配器（Lark 适配器一旦有网关接受过新 id 就会如此）会带着网关不认识的发送者连上它：其 README 说明了如何重新给出旧 id。`lanting access list` 显示每个发送者关联到了谁。生成配对码、关联和解除关联分别以 `channel_link.code_created`、`channel_link.created` 和 `channel_link.removed` 记入审计日志。
- 用 `lanting invite create` 创建的邀请码照常有效：它们放行发送者，但不把发送者关联到任何人。

**Web 聊天中的聊天应用聊天。** 连接之后，用户在该聊天应用中与某个 Agent 的聊天也会列在该 Agent 的 Web 聊天中，位于 **in chat apps** 下，并标注所属应用（`GET /agents/{id}/channel-chats`）；只列出用户本人的聊天，绝不包括其他人与该 Agent 的聊天。这类聊天以只读方式打开：显示其消息，以及 `/retry` 和 `/undo` 留下的版本，可以像在 Web 聊天中一样切换。消息输入框的位置会显示一行说明，指出该聊天存在于应用中并在那里继续，旁边有 **continue on the web**（`POST /agents/{id}/chats/{chat}/move`）。该操作会永久迁移聊天：它成为用户的 Web 聊天之一；如果它是应用当前的聊天，应用的下一条消息会开启一个新聊天；在其中创建的定时任务此后会投递到 Web 聊天；机器人会在应用中说明该聊天已迁移。当聊天中有回复正在进行或等待时，迁移会被拒绝；迁移与应用的消息按顺序处理，因此迁移之后不会有消息落入该聊天。机器人会注明之前已迁移的聊天，以免被误认为当前聊天。迁移以 `chat.moved_to_web` 记入审计日志。Agent 发送的文件只在用户本人的聊天（Web 聊天或已关联的聊天）中列出和下载，不包括它在聊天应用中发给其他人的文件。

生成链接需要账号上配置了机器人的用户名；否则页面只显示配对码：

```toml
[[channels.telegram.accounts]]
id           = "acme-bot"
bot_username = "acme_bot"    # Telegram 机器人的用户名，用于 https://t.me/acme_bot?start=<code>
```

关联成功后的回复可以像其他文本一样设置，用 `{name}` 表示账号名称：在 `[channel_texts.<channel>.<account>]` 下设置 `linked = "已连接到兰亭账号 {name}。"`。
