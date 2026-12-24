# 能力包
<a id="capability-packs"></a>

[English](../en/packs.md) | **简体中文**

某些 Agent 工作负载需要兰亭未内置于核心的能力（浏览器、代码解释器、厂商 CLI）。兰亭提供通用原语——bind mount、tmpfs mount、seccomp 放行——由外部能力包将它们组合起来。能力包位于独立的仓库中。`sudo lanting pack install <name>` 安装一个能力包（见[安装能力包](#installing-a-pack)）；`lanting update` 会列出能力包但不会更新它们（见[升级](install.md#upgrading)）。

Shell 命令会得到 `LANTING_CHAT`，即它们所服务的聊天的 id，在该聊天的每一轮中都相同（没有聊天的轮次中不设置，例如心跳和定时任务）：在命令之间保持状态的能力包工具（例如浏览器的会话）可以为每个聊天各保留一份，而不是让一个 Agent 的所有聊天共用一份。

| 能力包 | 仓库 | 描述 |
|------|-----------|-------------|
| Browser | [lanting-pack-browser](https://github.com/amplimit/lanting-pack-browser) | Playwright CLI + Chromium，用于网页浏览 |
| Video | [lanting-pack-video](https://github.com/amplimit/lanting-pack-video) | `/watch` 技能（claude-video）+ ffmpeg：视频的帧、缩略图拼图和字幕，提取声音供 `transcribe` 转写，以及截取片段 |
| Semantic | [lanting-pack-semantic](https://github.com/amplimit/lanting-pack-semantic) | `search_files` 和 `search_chats`：按含义和词语搜索工作区的文本文件和所有者过去的聊天，支持任何语言（multilingual-e5-small，在 CPU 上运行；需要兰亭 0.4.0 或更高版本） |

## 能力包清单
<a id="pack-manifest"></a>

`lanting pack` 从能力包的归档中读取它（[#520](https://github.com/amplimit/lanting/issues/520)）。发布版中还没有它的能力包，请按其 README 安装。

每个能力包在顶层带有 `pack.toml`：它需要什么，由兰亭在不认识该能力包的情况下应用。兰亭不认识的键会被拒绝，`seccomp` 也会被拒绝：能力包永远不会放宽系统调用黑名单。

| 键 | 含义 |
|-----|------|
| `name` | 小写字母、数字和 `-`，以字母开头 |
| `version`、`lanting` | 能力包的版本，以及它至少需要的兰亭版本，`major.minor.patch` |
| `description` | `{ en = "...", zh = "..." }`，`zh` 可省略 |
| `installer`、`uninstaller` | 能力包中的脚本，以 root 身份运行，用于安装（及更新）和移除；它们启动的进程不会比它们活得更久，所以服务应是它们安装的 systemd unit（[运行方式](#installing-a-pack)） |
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

`lanting pack install` 把它安装的每个能力包解压后保存在 `/var/lib/lanting/packs/<name>/`（技能从这里复制，`lanting pack remove` 从这里运行卸载脚本），并在 `/etc/lanting/packs/<name>.toml` 中保留一条记录：清单、能力包的来源、它的 SHA-256、签名是否经过验证、安装的时间和安装者，以及它的哪些挂载目录是它创建的：移除时只会删除这些目录，而且只在没有其他已安装的能力包也声明它们、也没有声明位于其中或包含它们的挂载时才删除。

## 安装能力包
<a id="installing-a-pack"></a>

`lanting pack` 在网关所在的主机上以 root 身份安装、更新、列出和移除能力包。它是一条命令而不是仪表盘上的页面，这是有意为之：能力包的安装脚本以 root 身份运行，可能会安装系统软件包，所以安装它的人应当能先看清它是什么、是否适合公司（IT，或懂系统的 AI）。

```bash
sudo lanting pack install browser            # amplimit 的浏览器能力包，最新发布版
sudo lanting pack install video@0.2.0        # 最新版之外的某个发布版
sudo lanting pack install ./my-pack.tar.gz   # 来自别处的能力包归档
sudo lanting pack list
sudo lanting pack update                     # 每个从发布版安装的能力包，更新到更新的发布版
sudo lanting pack remove video
```

- **按名称**：`browser`、`video` 或 `semantic`（或 `lanting-pack-<name>`），用 `@VERSION` 指定最新版之外的发布版。从 `amplimit/lanting-pack-<name>` 下载该发布版的 `lanting-pack-<name>-<version>.tar.gz`，连同它必须吻合的 `.sha256` 和它的 `.minisig`。其他能力包从文件安装。
- **从文件安装**：文件旁边若有 `.sha256` 和 `.minisig`，同样会被核对。它们只作为普通文件读取（不经过链接），最大 64 KiB。
- **签名**：官方发布版用 minisign 签名，验证它们的公钥随 `lanting` 一起发布。签名能否验证、验证不通过的能力包能否安装，在解压或解析能力包的任何内容之前就已判定。官方发布版必须通过验证：一旦某个兰亭版本带上发布密钥，验证不通过或没有 `.minisig` 的发布版都会被拒绝，加不加 `--unsigned-ok` 都一样。验证不通过或没有签名的能力包文件，只有加上 `--unsigned-ok` 才会安装，并记录为未签名。已安装版本通过了验证的能力包，绝不会被验证不通过的版本替换，加不加 `--unsigned-ok` 都一样：要安装那个版本，请先移除它。由这些公钥之一签名、却验证不了归档的签名，在任何情况下都会被拒绝：这个归档不是被签名的那个。发布密钥尚未生成，所以在某个兰亭版本带上它之前，官方发布版也只有加上 `--unsigned-ok` 才会安装，提示信息会说明：一旦密钥发布，这条路就不再可行。
- **检查**：归档中只能有目录和普通文件，路径都在归档之内，`pack.toml` 位于顶层或唯一的顶层目录中。清单按[上文](#pack-manifest)读取；它必须适用于当前或更旧的兰亭（`lanting`），发布版的清单必须与该发布版的名称和版本一致。它列出的安装脚本、卸载脚本和技能必须都在归档中。
- **同意**：随后它会说明能力包要求什么：来源、SHA-256 和签名、以 root 身份运行的安装脚本、每个 Agent 沙箱都会得到的挂载和 tmpfs，以及启用了它的 Agent 的限额、技能、设置和 MCP 服务器，并指出哪些服务器想要读取所有者的聊天。回答 yes 后才会安装；`--yes` 表示不经询问直接同意，在无人可问的地方必须给出。
- **安装**：它的文件通过一次重命名放入 `/var/lib/lanting/packs/<name>/`（属于 root，权限 0755，归档中不可执行的文件为 0644），安装脚本以 root 身份从那里运行，记录写入 `/etc/lanting/packs/<name>.toml`（权限 0644），`installed_by` 为运行 `sudo` 的用户（`SUDO_USER`）。`/var/lib/lanting` 和 `/var/lib/lanting/packs` 不存在时会被创建（属于 root，0755）；其中任何一个是链接、不是目录、不属于 root，或者组用户或其他用户可写，`lanting pack` 都会拒绝继续。清单中安装前不存在的挂载目录归该能力包所有：移除它时只会删除这些目录。
- **安装脚本的运行方式**：没有输入，umask 为 0022，环境是独立的：`PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`、`HOME=/root`、`LANG=C`，以及 `lanting pack` 自身环境中若有的 `http_proxy`、`https_proxy` 和 `no_proxy`（大小写均可）；运行 `lanting pack` 时的其他环境变量都不会传入，所以能力包自己的变量（例如浏览器能力包的 `LANTING_PACK_SKIP_DEPS`）到不了安装脚本。它在独立的 cgroup（`/sys/fs/cgroup/lanting-pack-<pid>-<start>-<n>`，取自创建它的 `lanting pack` 的 pid 和启动时间）中运行，在开始之前就已加入，所以它启动的每个进程都在其中，调用 `setsid` 或两次 fork 的进程也不例外。安装脚本结束时（无论成功还是失败）、运行超过 30 分钟时，以及 `lanting pack` 在它运行期间收到 SIGINT（Ctrl-C）、SIGTERM 或 SIGHUP（连接挂断）时，这个 cgroup 中的每个进程都会被杀掉并等到退出，cgroup 随后删除：安装脚本启动的进程不会比它活得更久。所以安装脚本不能留下常驻进程（留下的会被杀掉，并给出警告）；需要服务的能力包应安装一个 systemd unit，由 systemd 启动和运行。无法使用 cgroup v2 的地方，`lanting pack` 会给出警告，改为在独立的进程组中运行安装脚本，并以同样方式杀掉这个进程组；离开该进程组的进程（通过 `setsid` 或两次 fork）则不会被杀掉。卸载脚本也以同样方式运行。
- **恢复原样**：安装脚本失败或被终止（运行太久，或 `lanting pack` 收到上述信号之一），在写入记录之前收到上述信号，或者记录无法写入时，能力包保持原样，`lanting pack` 以错误退出，并说明撤销了什么：在能力包挂载中创建的目录被删除，设置文件恢复原样；若是更新，原版本的文件通过一次交换放回，记录仍是原来的那条；若是首次安装，它的文件被删除，不写入记录。安装脚本做的其他改动（例如系统软件包）不会撤销。如果恢复也失败，提示信息会说明各个文件在哪里，以及如何手动完成。卸载脚本失败或被终止时，能力包仍保持安装：记录和文件都不变。在记录写入之后才收到的信号（例如正在删除原版本的文件时）不会撤销任何东西：`lanting pack` 会做完，说明能力包已安装、收到了信号，然后以错误退出；卸载脚本运行完之后才收到的信号会让移除做完，并同样说明。`lanting pack update` 收到信号时，处理完当前这个能力包就停下，无论它是更新成功了还是恢复了原样。
- **以其他方式中断**：被 SIGKILL 杀掉的 `lanting pack`，或者停机，都来不及恢复任何东西。下一个取得锁的 `lanting pack` 会处理它留下的东西，并逐项说明。它的脚本的 cgroup（按 pid 和启动时间判定，创建它的 `lanting pack` 已不在）若已为空，会被删除；若其中仍有进程，则拒绝继续并列出这些进程，因为它的安装脚本可能还在安装（apt、dpkg）：等它结束，或者杀掉它（`echo 1 | sudo tee /sys/fs/cgroup/<name>/cgroup.kill`），然后再运行 `lanting pack`。它还会删除它解压能力包用的目录（`/var/lib/lanting/packs/.stage-*`）和尚未就位的记录（`/etc/lanting/packs/.<name>.toml.part`）；并指出 `/var/lib/lanting/packs` 中哪些能力包的文件没有记录（安装或移除中途被中断：重新安装该能力包，或删除它的文件）。如果某个解压目录中是记录所写的版本，而能力包的文件却是另一个版本，说明一次更新在原版本放回之前被中断：`lanting pack` 会说明这一点，给出放回它的命令，并在放回之前拒绝继续。记录无法读取的能力包的解压目录也会保留，因为其中可能是唯一完好的版本，并同样拒绝继续，直到记录处理好为止。
- **更新**：`lanting pack update [name]` 为每个从发布版安装的能力包安装更新的发布版，过程与安装相同。从文件安装的能力包，用 `lanting pack install` 安装更新的文件来更新；相同或更旧的版本会被拒绝。能力包的文件一步与旧文件交换，其设置所在的文件保持原样，无论其安装脚本写入什么。
- **列出**：`lanting pack list` 显示每个能力包的版本、来源、签名以及是否有更新的发布版。`lanting update` 的表格中也显示这些。
- **移除**：`lanting pack remove <name>` 以 root 身份运行卸载脚本，然后删除记录、该能力包安装的挂载目录（链接只删除链接本身，绝不删除它指向的内容）和它的文件。当另一个已安装的能力包也有其中某个挂载，或者有位于其中的挂载时，会被拒绝：请先移除那个能力包。它自己的某个挂载若位于另一个能力包的挂载之中，或包含另一个能力包的挂载，则保留不删。安装脚本添加的系统软件包会保留：如果没有其他程序需要，请自行移除。

同一时间只有一个 `lanting pack` 修改能力包：它持有 `/var/lib/lanting/packs/.lanting-pack.flock` 上的锁，另一个最多等待两秒，然后被拒绝。

## 已安装的能力包
<a id="installed-packs"></a>

网关在启动时读取 `/etc/lanting/packs` 中的记录，每当有记录被添加、修改或删除时再次读取：已安装的能力包作用于安装之后启动的 Agent，无需重启网关。正在运行的 Agent 保留它启动时的挂载，直到它被重启。网关会在日志中记下它发现的每个已安装、已更新或已移除的能力包。

- 只读取这样的记录：它是 root 所有、其他人不能写入的普通文件，所在目录是 root 所有、其他人不能在其中写入的目录，文件名是它所记录的能力包的名字（`browser` 的记录是 `browser.toml`），并且通过检查；其他记录都会被忽略，并在网关的日志中给出警告。
- 每个已安装能力包的 `[[mounts]]` 都出现在每个 Agent 的沙箱中，与 `[[extra_mounts]]` 并列，只读，位于清单给出的路径。Agent 启动时，每个挂载都会沿途解析所有符号链接（视频能力包的 `/opt/lanting/ffmpeg` 就是一个），解析结果必须仍是 `/opt/lanting` 或 `/usr/share/lanting` 下的目录。路径（以及符号链接的目标）从 `/` 起经过的每一级目录，以及解析结果本身，都必须归 root 所有且其他人不能写入（组和其他用户都不可写）：能写入其中任何一个目录的其他人都能让挂载指向任意位置。解析到其他地方或未通过这些检查的挂载会被拒绝，不存在的会被略过；Agent 在没有它的情况下启动，网关日志会说明原因，在原因改变之前只说一次。`[[extra_mounts]]` 指定了相同路径时，使用 config.toml 中的那一项。
- 这些检查在 Agent 启动时进行；沙箱稍后绑定该路径时会再次跟随其中的链接。在这之间能修改链接或沿途目录的人仍可能让挂载指向别处，但通过这些检查之后，只有 root 能写入其中任何一个。
- config.toml 的 `[[tmpfs_mounts]]` 设置了的 tmpfs 挂载按其设置使用，与挂载一样以 config.toml 为准：在同一路径上要求更大空间的能力包得不到它，网关日志会写明该能力包和两个大小。config.toml 中的 `size_mb = 0` 是内核默认值（宿主机内存的一半），与其他大小一样是 config.toml 的选择。config.toml 未设置的路径得到一个挂载，大小取已安装能力包所要求的最大值；能力包不能要求 0。

`lanting doctor` 列出已安装的能力包，以及每个是否经过签名，并标出网关忽略的记录和 Agent 启动时会缺少的挂载：区分不存在的（重新安装该能力包）和被拒绝的（检查其链接指向哪里，以及沿途目录归谁所有）。
