# 配置
<a id="configuration"></a>

[English](../en/configuration.md) | **简体中文**

网关配置位于 `~/.config/lanting/config.toml`：

```toml
listen = "127.0.0.1:8080"
db_path = "~/.local/share/lanting/lanting.db"
```

记忆、技能和过去的聊天都按关键词搜索。早期版本用于向量搜索的 `[embedding]` 自 v0.3.3 起被忽略：仍包含它的配置可以启动，但会给出警告，该段可以删除。

配置修改会实时生效：`allowed_origins`、`dashboard_urls`、`[local_access]`、`[llm] default_model`、`[[llm.models]]`、`[channels]` 和 `[[bindings]]` 就地应用，其他修改（`listen`、`db_path`、各种路径等）会记录为需要 `lanting gateway restart` 才能生效——网关从不自行重启。在 `[channels]` 中，谁可以联系机器人（`dm_policy`、`allow_from`、`group_policy`、`allow_groups`、`admins`、`bot_username`）对下一条消息生效。新增的账户可以立即接入；移除的账户，或修改了 `adapter_token_ref` 的账户，其适配器的会话会被关闭，为它保留的内容（等适配器恢复时补发的回复）也会丢弃，于是适配器重新连接，凭新的令牌接入或被拒绝。修改 `[[bindings]]` 后，下一条消息就按新的绑定路由，新绑定的 Agent 也可以发送消息，不会关闭任何会话。`[workspace] browse`、`[tasks] enabled`、`[channel_texts]`、`[transcription]`、`[video]`、`[attachments]` 以及 `[agents]` 的 `memory_total_mb` 和 `memory_reserve_mb` 也会就地应用。每个 Agent 的资源限制来自 Agent 的角色策略，而不是全局配置块；`[agents]` 为所有 Agent 的内存设一个总上限。

<a id="local-access"></a>
## 主机上的用户

在网关主机上，root、网关运行所用的用户以及 `sudo` 和 `wheel` 组的成员无需登录就能使用管理 API 和 Dashboard（见[网关主机上信任谁](security.md#local-users)）。`[local_access]` 可以按用户名或 uid（`33` 或 `"33"`）再放行其他用户：

```toml
[local_access]
users = ["www-data", "ada"]   # 反向代理的用户、一位同事的用户
```

它就地生效，可以写在文件末尾。列在这里的用户能做运维者能做的一切，所以绝不要列适配器的用户。以下情况需要它：

- **本机上的反向代理配合 `trust_header`**：写代理运行所用的用户（nginx：Debian 和 Ubuntu 上是 `www-data`，其他发行版是 `nginx`；Caddy：`caddy`；可用 `ps -o user= -C nginx` 查看）。不写也能工作，但主机上的其他用户也能设置身份头，网关启动时会发出警告。一旦 `users` 列出了用户（比如一位同事），就只有列出的才会被当作代理，所以也要写上代理的用户；
- **反向代理指向没有开启兰亭登录的 Dashboard**，例如由代理自己要求密码。改为开启[兰亭的登录](accounts.md#accounts)则不需要写；
- **监控程序**，以自己的用户访问 `listen` 上除 `/healthz`（对所有人应答）以外的地址；
- **不是主机管理员的人**，在登录关闭时使用 `lanting`、`curl` 或到 Dashboard 的 SSH 隧道；
- **容器里的网关**，由容器外的程序进入容器的网络命名空间来访问：它的用户显示为 uid 65534，即 `nobody`。LXD 的 proxy 设备以容器的 root 身份连接，不需要写。

用户和组只从 `/etc/passwd` 和 `/etc/group` 读取：兰亭的二进制是静态链接的，不会查询 SSSD 或 LDAP。因此来自目录服务的用户会被拒绝，管理员也一样，除非按 uid 列出（用 `id -u` 查看）；由 `/etc/sudoers.d` 中的文件允许使用 `sudo`、但不在 `sudo` 或 `wheel` 组里的用户，例如某些云镜像的默认用户，也会被拒绝，直到列出。这两种人都可以用 `sudo lanting`。读不到这两个文件时，只有 root、网关自己的用户和按 uid 列出的用户能进入。

连接属于哪个用户，由内核告诉网关：先问 `sock_diag`；它查不到时（内核没有 `tcp_diag` 模块），再读 `/proc/net/tcp`。对同一用户的拒绝，每分钟最多记录一次日志。

`"*"` 放行主机上的所有用户，包括适配器的用户，与 0.4.6 之前相同：只用于没有任何程序处理陌生人输入的主机，或内核无法告诉网关连接属于谁的情况。

<a id="agents-memory"></a>
## Agent 的内存

每个 Agent 的内存限制（其策略的 `resource_limits.memory_mb`）是上限，不是预留：十个 1536 MB 的 Agent 都在各自的限制之内，却放不进一台 8 GB 的主机；而 Agent 打开的一个浏览器页面，在每个打开页面的聊天里都可能占用几百 MB。`[agents]` 为所有 Agent 设一个共同的上限，即它们的父 cgroup `/sys/fs/cgroup/lanting` 的 `memory.max`：

```toml
[agents]
memory_total_mb = "auto"   # 或 MB 数；0 表示不设上限
memory_reserve_mb = 1024   # "auto" 为主机留下的内存
```

`"auto"`（默认）是主机内存（`/proc/meminfo` 的 `MemTotal`，在 LXD 容器内是容器的内存）减去 `memory_reserve_mb`，后者留给网关、渠道适配器和系统。上限至少为 512 MB，即默认策略下一个 Agent 的限制。得不出有效上限的设置（预留不小于主机内存，或上限低于 512 MB）不会被应用：网关会记录原因，Agent 保持原有的上限。网关在启动时和配置修改时写入上限，不重启任何 Agent，并记录上限、主机内存和 Agent 当前的用量。把上限降到 Agent 当前用量以下时，内核会先回收它们的内存，然后只在 Agent 的 cgroup 内触发 OOM 终止进程，绝不会波及网关或主机上的其他程序。写入要等 Agent 降到上限以下才返回，所以网关不在处理请求的线程上写入，并在日志中记录 Agent 写入前后的用量以及被终止的进程数。只有在 `LANTING_SPAWNER=subprocess` 下 Agent 才没有 cgroup，此时不设任何上限。

`lanting doctor` 显示生效的上限、Agent 的用量，以及网关尚未应用时 config.toml 得出的上限。设置无法应用时它会警告；当前运行的 Agent 的内存限制加起来超过上限（未设上限时为主机内存），或其中有 Agent 没有限制时，它也会警告：Agent 很少同时达到峰值，所以这是警告而不是错误。doctor 加总的是正在运行的 Agent 的 cgroup 的 `memory.max`，因为 Agent 的限制来自其角色、团队和自身设置，只有网关会把它们合起来；未运行的 Agent 不计入。指标中也有上限和用量（见[指标](dashboard.md#metrics)）。

网关启动时把自己的 `oom_score_adj` 设为 -900（若已经更低，例如 systemd 的 `OOMScoreAdjust=` 所设，则保持不变），它启动的每个进程（Agent，以及它自己的辅助进程：`web_fetch` 的页面转换程序、唤醒检查、`claude -p`、网络和升级工具）都以 +500 启动，而不是继承网关的值，因此主机内存耗尽时，内核会先终止这些进程，而不是网关、渠道适配器或 sshd。此项始终开启。降低自身的值需要主机用户命名空间中的 `CAP_SYS_RESOURCE`：主机上的 root 有，非特权容器（LXD 等）中的 root 没有。在那里，网关会记录无法设置并保持原值，它启动的进程虽仍以 +500 启动，却可以把自己的值调回到与网关相同。

<a id="web-search"></a>
## 网页搜索

Agent 可使用由网关代为执行的 `web_search` 工具，因此没有网络出口的 Agent 也能使用，搜索密钥也不会进入沙箱。该工具返回标题、URL、摘要和发布日期，Agent 会被要求以纯链接形式引用 URL。在默认的 `provider = "auto"` 下，每个 Agent 所有者的搜索使用以下各项中第一个其拥有密钥的后端：

1. Brave、Tavily 或 Exa 的密钥，以凭据形式添加为 `search:brave`、`search:tavily` 或 `search:exa`（`lanting credential add search:brave <key>`）；
2. 其 OpenRouter LLM 密钥，在列出了 `openrouter:` 模型时，通过 OpenRouter 基于 Exa 的网页搜索（每次约 $0.007，消耗 OpenRouter 额度）。搜索使用 `[search] openrouter_model`；未设置时，若默认模型是 OpenRouter 模型则用默认模型，否则用列表中第一个 OpenRouter 模型；
3. 位于 `searxng_url` 的 SearXNG 实例，无需密钥（需启用其 `json` 格式）。

若某个后端失败（配额用尽、服务中断、密钥被拒），会尝试下一个。一个都没有时不提供该工具；`lanting doctor` 和 `GET /search` 会显示所用的后端。每次搜索都会连同查询内容记入审计日志 `web.search`，同一用户的所有 Agent 合计每分钟最多搜索 `per_user_per_minute` 次。策略权限 `can_search_web`（默认开启）可移除该工具。在 `lanting gateway restart` 时生效：

```toml
[search]
provider = "auto"            # 或 off、brave、tavily、exa、openrouter、searxng
searxng_url = "http://127.0.0.1:8888"
max_results = 5              # 1 到 10；Agent 可自行指定数量
per_user_per_minute = 20     # 0 表示不限

[search.base_url]            # 可选：brave、tavily、exa
brave = "https://search-proxy.internal.example"
```

<a id="reading-web-pages"></a>
## 读取网页

Agent 还可使用由网关代为执行的 `web_fetch` 工具：Agent 提供 URL 和想了解的内容，网关读取页面并通过一次模型调用基于页面作答，Agent 得到的是答案而非页面本身。没有网络出口的 Agent 也能使用，长页面也只占用 Agent 上下文中答案的篇幅。

- 网关会把 `http` 升级为 `https`，拒绝包含用户名或密码的 URL，并只连接公网地址（在 DNS 解析后及每次重定向时检查，范围与 Agent 防火墙相同，另加网关主机自身的地址）。同一主机内的重定向会被跟随；跳转到其他主机的重定向会返回给 Agent，由它再发起一次调用读取。
- HTML 转换为 Markdown 并将链接改为绝对地址，PDF 转换为文本，Word 文档、电子表格和演示文稿（连同演讲者备注）按与在聊天中发送时相同的方式转换为 Markdown，文本和 JSON 按原样读取；没有文本层的 PDF（扫描件）会被告知是扫描件，因为 `web_fetch` 只读取文本；GBK 等旧字符集会被解码。页面最多读取 10 MB，答案每次覆盖页面的 100,000 个字符；结果会告知 Agent 继续读取的偏移量。转换后的页面按 Agent 缓存 15 分钟。
- 页面在网关二进制的一个子进程中解析，该子进程在异步运行时启动之前创建，没有网络（独立的网络命名空间）、不能获取新权限、地址空间为 1 GB、CPU 时间 20 秒、不能写文件，30 秒后被终止；网关以 root 运行时，子进程以 `nobody` 身份运行。以其他用户运行的网关需要非特权用户命名空间来创建子进程，否则 `web_fetch` 会失败；网关在启动时检查这一点并记录警告。子进程仍可读取其用户有权读取的文件，因此请保持网关文件的私密性。页面 URL 通过 stdin 传给子进程，而不是放在参数中。导致解析器崩溃或卡住的页面只会让该次调用失败。转换后的文本每页最多保留 8 MB，15 分钟缓存最多占用 128 MB。
- 若 Agent 的 `allowed_models` 允许且其所有者拥有该提供方的凭据，答案由 `[fetch] model` 生成，否则使用 Agent 自身的模型，并像 Agent 自身的调用一样计费：计入 Agent 所有者的凭据和 Agent 的 token 预算。整次调用限时 75 秒。
- Agent 只能读取网关看到来自其模型之外的 URL：用户发给它的消息中（WebChat 和渠道）、`web_search` 结果中、以这种方式读取的页面上的链接，或重定向目标，有效期为网关启动后的 24 小时内。模型自身的文本和其他工具的输出（shell 命令、文件、MCP 服务器）都不会新增可读 URL，因此模型无法把 Agent 中的数据塞进它自选的 URL。策略 `network_policy.allowed_domains` 中的域名（一个域名同时匹配其子域名）无需满足上述条件即可读取，路径和查询不限；仅因域名被允许而读取的页面上的链接和重定向不会被记录，因为这类页面可能回显模型放进 URL 的内容。`blocked_domains` 中的域名永远不会被读取。被拒绝的 URL 不会被回显。
- 每次通过策略和速率检查的调用都会连同 URL 记入审计日志 `web.fetch`，同一用户的所有 Agent 合计每分钟最多读取 `per_user_per_minute` 个页面。策略权限 `can_fetch_web`（默认开启）可移除该工具；升级时，对已关闭 `can_search_web` 或 `can_access_network` 的角色和 Agent 覆盖配置，会一并关闭此权限。在 `lanting gateway restart` 时生效：

```toml
[fetch]
model = "openrouter:deepseek/deepseek-v4.1-flash-1017"   # 可选，须为 [[llm.models]] 之一
per_user_per_minute = 30     # 0 表示不限
```

允许和屏蔽的域名可在多个层级设置，且只会叠加：Agent 获得所有层级的条目，屏蔽优先于允许。

- 运维者用 `[network] blocked_domains = ["example.com"]` 为所有 Agent 屏蔽域名（重启后生效）。
- 团队管理员在角色策略中设置 `network_policy.allowed_domains` 和 `blocked_domains`，作用于成员的 Agent。属于多个角色的成员会获得所有角色的屏蔽域名。
- 每个用户可为自己的所有 Agent 维护列表（`GET` 和 `PUT /me/domains`，或 Agent 设置页面），每个 Agent 也有自己的列表（`PATCH /agents/{id}/web`，带 `allowed_domains` 和 `blocked_domains`）。二者都不能移除上级设置的条目。

条目为 `example.com`（涵盖其子域名）或 `*.example.com` 这样的域名，使用 ASCII（国际化域名用 punycode），至少包含一个点；每个列表最多 500 条。列表对 `web_fetch` 立即生效：网关在每次调用时解析。若无法读取某用户自己的列表，该用户的 Agent 在恢复之前都无法使用 `web_fetch`。
