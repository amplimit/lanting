# 能力包
<a id="capability-packs"></a>

[English](../en/packs.md) | **简体中文**

某些 Agent 工作负载需要兰亭未内置于核心的能力（浏览器、代码解释器、厂商 CLI）。兰亭提供通用原语——bind mount、tmpfs mount、seccomp 放行——由外部能力包将它们组合起来。能力包位于独立的仓库中，安装在 `/opt/lanting/<pack>/` 下。`lanting update` 会列出它们但不会更新它们：请运行能力包较新版本的 `setup.sh`（见[升级](install.md#upgrading)）。

Shell 命令会得到 `LANTING_CHAT`，即它们所服务的聊天的 id，在该聊天的每一轮中都相同（没有聊天的轮次中不设置，例如心跳和定时任务）：在命令之间保持状态的能力包工具（例如浏览器的会话）可以为每个聊天各保留一份，而不是让一个 Agent 的所有聊天共用一份。

| 能力包 | 仓库 | 描述 |
|------|-----------|-------------|
| Browser | [lanting-pack-browser](https://github.com/amplimit/lanting-pack-browser) | Playwright CLI + Chromium，用于网页浏览 |
| Video | [lanting-pack-video](https://github.com/amplimit/lanting-pack-video) | `/watch` 技能（claude-video）+ ffmpeg：视频的帧、缩略图拼图和字幕，提取声音供 `transcribe` 转写，以及截取片段 |
| Semantic | [lanting-pack-semantic](https://github.com/amplimit/lanting-pack-semantic) | `search_files` 和 `search_chats`：按含义和词语搜索工作区的文本文件和所有者过去的聊天，支持任何语言（multilingual-e5-small，在 CPU 上运行；需要兰亭 0.4.0 或更高版本） |

## 能力包清单
<a id="pack-manifest"></a>

尚未使用：`lanting pack` 从包含它的版本起读取它（[#520](https://github.com/amplimit/lanting/issues/520)）。在此之前，请按能力包的 README 安装。

每个能力包在顶层带有 `pack.toml`：它需要什么，由兰亭在不认识该能力包的情况下应用。兰亭不认识的键会被拒绝，`seccomp` 也会被拒绝：能力包永远不会放宽系统调用黑名单。

| 键 | 含义 |
|-----|------|
| `name` | 小写字母、数字和 `-`，以字母开头 |
| `version`、`lanting` | 能力包的版本，以及它至少需要的兰亭版本，`major.minor.patch` |
| `description` | `{ en = "...", zh = "..." }`，`zh` 可省略 |
| `installer`、`uninstaller` | 能力包中的脚本，以 root 身份运行，用于安装（及更新）和移除 |
| `skills` | 能力包中的路径，每个是一个 `SKILL.md` 或包含它的目录，放入启用了该能力包的 Agent 的工作区 |
| `[limits]` | `memory_mb`、`pids_max`：启用了该能力包的 Agent 至少需要的限额 |
| `[[mounts]]` | `/opt/lanting` 或 `/usr/share/lanting` 下的 `path`，只读，与 `[[extra_mounts]]` 一样对每个 Agent 可见 |
| `[[tmpfs]]` | `path = "/dev/shm"`，`size_mb` 最多 2048，且不超过 `limits.memory_mb`（它的页面计入内存） |
| `[[settings]]` | `name`、`file`（在能力包的某个挂载中，每行 `name=value`）、`type`（`int`、`bool` 或 `string`）、`default`、`int` 的 `min` 和 `max`、`description` |
| `[mcp_servers.<name>]` | 与策略的 `mcp_servers` 写法相同，但限制更多：只能是能力包安装在 `/usr/share/lanting/mcp-servers` 中的 `binary`，不能是远程 `url`；`extra_paths_ro` 只能在 `/usr/share/lanting` 之下或能力包的挂载中，不能有 `extra_paths_rw`；不能写 `enabled = false`；`env` 中不能有 `secret:` 值（密钥由 Agent 所有者提供），也不能设置 `LD_*`、`DYLD_*`、`LANTING_*`、`PATH`、`HOME`、`ENV`、`BASH_ENV`、`GCONV_PATH`、`GLIBC_TUNABLES`、`PYTHONPATH`、`PYTHONHOME`、`PYTHONSTARTUP`、`PYTHONUSERBASE`、`NODE_OPTIONS`、`NODE_PATH`、`PERL5LIB`、`PERL5OPT`、`PERLLIB`、`RUBYOPT`、`RUBYLIB`（不区分大小写）。`chats = true` 本身不授予任何权限：启用能力包时，该服务器以关闭所有者聊天的状态加入，只有 Agent 的所有者能在 Agent 自己的设置中打开（角色中不行） |

例如浏览器能力包的清单：

```toml
name = "browser"
version = "0.1.0"
lanting = "0.4.0"
installer = "setup.sh"
uninstaller = "uninstall.sh"
skills = ["SKILL.md"]
description = { en = "Playwright CLI and Chromium, for pages web_fetch cannot read." }

[limits]
memory_mb = 1536
pids_max = 256

[[mounts]]
path = "/opt/lanting/node"

[[mounts]]
path = "/opt/lanting/playwright-cli"

[[tmpfs]]
path = "/dev/shm"
size_mb = 1024

[[settings]]
name = "max_browsers"
file = "/opt/lanting/playwright-cli/settings.conf"
type = "int"
default = 2
min = 0
max = 100
description = { en = "Browsers one agent may run at once; 0: no limit." }
```

`lanting pack install` 把它安装的每个能力包解压后保存在 `/var/lib/lanting/packs/<name>/`（技能从这里复制，`lanting pack remove` 从这里运行卸载脚本），并在 `/etc/lanting/packs/<name>.toml` 中保留一条记录：清单、能力包的来源、它的 SHA-256、签名是否经过验证、安装的时间和安装者，以及它的哪些挂载目录是它创建的：移除时只会删除这些目录，而且只在没有其他已安装的能力包也声明它们时才删除。

## 已安装的能力包
<a id="installed-packs"></a>

网关在启动时读取 `/etc/lanting/packs` 中的记录，每当有记录被添加、修改或删除时再次读取：已安装的能力包作用于安装之后启动的 Agent，无需重启网关。正在运行的 Agent 保留它启动时的挂载，直到它被重启。网关会在日志中记下它发现的每个已安装、已更新或已移除的能力包。

- 只读取这样的记录：它是 root 所有、其他人不能写入的普通文件，所在目录是 root 所有、其他人不能在其中写入的目录，文件名是它所记录的能力包的名字（`browser` 的记录是 `browser.toml`），并且通过检查；其他记录都会被忽略，并在网关的日志中给出警告。
- 每个已安装能力包的 `[[mounts]]` 都出现在每个 Agent 的沙箱中，与 `[[extra_mounts]]` 并列，只读，位于清单给出的路径。Agent 启动时，每个挂载都会沿途解析所有符号链接（视频能力包的 `/opt/lanting/ffmpeg` 就是一个），解析结果必须仍是 `/opt/lanting` 或 `/usr/share/lanting` 下的目录。路径（以及符号链接的目标）从 `/` 起经过的每一级目录，以及解析结果本身，都必须归 root 所有且其他人不能写入（组和其他用户都不可写）：能写入其中任何一个目录的其他人都能让挂载指向任意位置。解析到其他地方或未通过这些检查的挂载会被拒绝，不存在的会被略过；Agent 在没有它的情况下启动，网关日志会说明原因，在原因改变之前只说一次。`[[extra_mounts]]` 指定了相同路径时，使用 config.toml 中的那一项。
- 这些检查在 Agent 启动时进行；沙箱稍后绑定该路径时会再次跟随其中的链接。在这之间能修改链接或沿途目录的人仍可能让挂载指向别处，但通过这些检查之后，只有 root 能写入其中任何一个。
- config.toml 的 `[[tmpfs_mounts]]` 设置了的 tmpfs 挂载按其设置使用，与挂载一样以 config.toml 为准：在同一路径上要求更大空间的能力包得不到它，网关日志会写明该能力包和两个大小。config.toml 中的 `size_mb = 0` 是内核默认值（宿主机内存的一半），与其他大小一样是 config.toml 的选择。config.toml 未设置的路径得到一个挂载，大小取已安装能力包所要求的最大值；能力包不能要求 0。

`lanting doctor` 列出已安装的能力包，以及每个是否经过签名，并标出网关忽略的记录和 Agent 启动时会缺少的挂载：区分不存在的（重新安装该能力包）和被拒绝的（检查其链接指向哪里，以及沿途目录归谁所有）。
