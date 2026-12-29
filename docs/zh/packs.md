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
| `network` | 能力包的工具需要从 Agent 的沙箱联网时为 `true`，例如浏览器（默认 `false`）。它不授予任何权限：Agent 没有网络访问或只能访问允许的域名时，兰亭会加以说明（[网络访问](#network-access)）。这个键需要兰亭 0.4.5：更早的版本会拒绝它，所以使用它的能力包要设置 `lanting = "0.4.5"` 或更高 |
| `[limits]` | `memory_mb`、`pids_max`：启用了该能力包的 Agent 至少需要的限额 |
| `[[mounts]]` | `/opt/lanting` 或 `/usr/share/lanting` 下的 `path`，只读，与 `[[extra_mounts]]` 一样对每个 Agent 可见 |
| `[[tmpfs]]` | `path = "/dev/shm"`，`size_mb` 最多 2048，且不超过 `limits.memory_mb`（它的页面计入该限额） |
| `[[settings]]` | `name`、`file`（在能力包的某个挂载中，每行 `name=value`，不是 shell 文件：见[为 Agent 启用能力包](#enabling-a-pack-for-an-agent)中的**设置**）、`type`（`int`、`bool` 或 `string`）、`default`、`int` 的 `min` 和 `max`、`description` |
| `[mcp_servers.<name>]` | 与策略的 `mcp_servers` 写法相同，但限制更多：只能是能力包安装在 `/usr/share/lanting/mcp-servers` 中的 `binary`，不能是远程 `url`；`extra_paths_ro` 只能在 `/usr/share/lanting` 之下或能力包的挂载中，不能有 `extra_paths_rw`；不能写 `enabled = false`；`env` 中不能有 `secret:` 值（密钥由 Agent 所有者提供），也不能设置 `LD_*`、`DYLD_*`、`LANTING_*`、`PATH`、`HOME`、`ENV`、`BASH_ENV`、`GCONV_PATH`、`GLIBC_TUNABLES`、`PYTHONPATH`、`PYTHONHOME`、`PYTHONSTARTUP`、`PYTHONUSERBASE`、`NODE_OPTIONS`、`NODE_PATH`、`PERL5LIB`、`PERL5OPT`、`PERLLIB`、`RUBYOPT`、`RUBYLIB`（不区分大小写）。`chats = true` 本身不授予任何权限：该服务器在关闭所有者聊天的状态下运行，只有 Agent 的所有者能在 Agent 自己的 MCP 设置中写一个同名条目来打开（角色中不行） |

例如浏览器能力包的清单：

```toml
name = "browser"
version = "0.2.0"
lanting = "0.4.4"
installer = "setup.sh"
uninstaller = "uninstall.sh"
skills = ["SKILL.md"]
description = { en = "Playwright CLI and Chromium, for pages web_fetch cannot read." }

[limits]
memory_mb = 1024
pids_max = 256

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
- **签名**：官方发布版用 minisign 签名，验证它们的公钥随 `lanting` 一起发布。签名能否验证、验证不通过的能力包能否安装，在解压或解析能力包的任何内容之前就已判定。官方发布版必须用兰亭的发布密钥（id `5BCACC88FF8F6BBB`，0.4.4 起随兰亭发布）通过验证：验证不通过或没有 `.minisig` 的发布版都会被拒绝，加不加 `--unsigned-ok` 都一样。验证不通过或没有签名的能力包文件，只有加上 `--unsigned-ok` 才会安装，并记录为未签名。已安装版本通过了验证的能力包，绝不会被验证不通过的版本替换，加不加 `--unsigned-ok` 都一样：要安装那个版本，请先移除它。由这些公钥之一签名、却验证不了归档的签名，在任何情况下都会被拒绝：这个归档不是被签名的那个。能力包在开始签名之前做的发布版没有 `.minisig`，所以按名称安装会被拒绝：这样的能力包要从文件安装，连同它的 `.sha256` 一起下载，加上 `--unsigned-ok`。
- **检查**：归档中只能有目录和普通文件，路径都在归档之内，`pack.toml` 位于顶层或唯一的顶层目录中。清单按[上文](#pack-manifest)读取；它必须适用于当前或更旧的兰亭（`lanting`），发布版的清单必须与该发布版的名称和版本一致。它列出的安装脚本、卸载脚本和技能必须都在归档中。
- **同意**：随后它会说明能力包要求什么：来源、SHA-256 和签名、以 root 身份运行的安装脚本、每个 Agent 沙箱都会得到的挂载和 tmpfs，以及启用了它的 Agent 的限额、技能、设置和 MCP 服务器，并指出哪些服务器想要读取所有者的聊天。回答 yes 后才会安装；`--yes` 表示不经询问直接同意，在无人可问的地方必须给出。
- **安装**：它的文件通过一次重命名放入 `/var/lib/lanting/packs/<name>/`（属于 root，权限 0755，归档中不可执行的文件为 0644），安装脚本以 root 身份从那里运行，记录写入 `/etc/lanting/packs/<name>.toml`（权限 0644），`installed_by` 为运行 `sudo` 的用户（`SUDO_USER`）。`/var/lib/lanting` 和 `/var/lib/lanting/packs` 不存在时会被创建（属于 root，0755）；其中任何一个是链接、不是目录、不属于 root，或者组用户或其他用户可写，`lanting pack` 都会拒绝继续。清单中安装前不存在的挂载目录归该能力包所有：移除它时只会删除这些目录。
- **安装脚本的运行方式**：没有输入，umask 为 0022，环境是独立的：`PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`、`HOME=/root`、`LANG=C`，以及 `lanting pack` 自身环境中若有的 `http_proxy`、`https_proxy` 和 `no_proxy`（大小写均可）；运行 `lanting pack` 时的其他环境变量都不会传入，所以能力包自己的变量（例如浏览器能力包的 `LANTING_PACK_SKIP_DEPS`）到不了安装脚本。它在独立的 cgroup（`/sys/fs/cgroup/lanting-pack-<pid>-<start>-<n>`，取自创建它的 `lanting pack` 的 pid 和启动时间）中运行，在开始之前就已加入，所以它启动的每个进程都在其中，调用 `setsid` 或两次 fork 的进程也不例外。安装脚本结束时（无论成功还是失败）、运行超过 30 分钟时，以及 `lanting pack` 在它运行期间收到 SIGINT（Ctrl-C）、SIGTERM 或 SIGHUP（连接挂断）时，这个 cgroup 中的每个进程都会被杀掉并等到退出，cgroup 随后删除：安装脚本启动的进程不会比它活得更久。所以安装脚本不能留下常驻进程（留下的会被杀掉，并给出警告）；需要服务的能力包应安装一个 systemd unit，由 systemd 启动和运行。无法使用 cgroup v2 的地方，`lanting pack` 会给出警告，改为在独立的进程组中运行安装脚本，并以同样方式杀掉这个进程组；离开该进程组的进程（通过 `setsid` 或两次 fork）则不会被杀掉。卸载脚本也以同样方式运行。
- **恢复原样**：安装脚本失败或被终止（运行太久，或 `lanting pack` 收到上述信号之一），在写入记录之前收到上述信号，或者记录无法写入时，能力包保持原样，`lanting pack` 以错误退出，并说明撤销了什么：在能力包挂载中创建的目录被删除，设置文件恢复原样；若是更新，原版本的文件通过一次交换放回，记录仍是原来的那条；若是首次安装，它的文件被删除，不写入记录。安装脚本做的其他改动（例如系统软件包）不会撤销。如果恢复也失败，提示信息会说明各个文件在哪里，以及如何手动完成。卸载脚本失败或被终止时，能力包仍保持安装：记录和文件都不变。在记录写入之后才收到的信号（例如正在删除原版本的文件时）不会撤销任何东西：`lanting pack` 会做完，说明能力包已安装、收到了信号，然后以错误退出；卸载脚本运行完之后才收到的信号会让移除做完，并同样说明。`lanting pack update` 收到信号时，处理完当前这个能力包就停下，无论它是更新成功了还是恢复了原样。
- **以其他方式中断**：被 SIGKILL 杀掉的 `lanting pack`，或者停机，都来不及恢复任何东西。下一个取得锁的 `lanting pack` 会处理它留下的东西，并逐项说明。它的脚本的 cgroup（按 pid 和启动时间判定，创建它的 `lanting pack` 已不在）若已为空，会被删除；若其中仍有进程，则拒绝继续并列出这些进程，因为它的安装脚本可能还在安装（apt、dpkg）：等它结束，或者杀掉它（`echo 1 | sudo tee /sys/fs/cgroup/<name>/cgroup.kill`），然后再运行 `lanting pack`。它还会删除它解压能力包用的目录（`/var/lib/lanting/packs/.stage-*`）和尚未就位的记录（`/etc/lanting/packs/.<name>.toml.part`）；并指出 `/var/lib/lanting/packs` 中哪些能力包的文件没有记录（安装或移除中途被中断：重新安装该能力包，或删除它的文件）。如果某个解压目录中是记录所写的版本，而能力包的文件却是另一个版本，说明一次更新在原版本放回之前被中断：`lanting pack` 会说明这一点，给出放回它的命令，并在放回之前拒绝继续。记录无法读取的能力包的解压目录也会保留，因为其中可能是唯一完好的版本，并同样拒绝继续，直到记录处理好为止。
- **更新**：`lanting pack update [name]` 为每个从发布版安装的能力包安装更新的发布版，过程与安装相同。从文件安装的能力包，用 `lanting pack install` 安装更新的文件来更新；相同或更旧的版本会被拒绝。能力包的文件一步与旧文件交换，其设置所在的文件保持原样，无论其安装脚本写入什么。
- **列出**：`lanting pack list` 显示每个能力包的版本、来源、签名以及是否有更新的发布版。`lanting update` 的表格中也显示这些。
- **移除**：`lanting pack remove <name>` 以 root 身份运行卸载脚本，然后删除记录、该能力包安装的挂载目录（链接只删除链接本身，绝不删除它指向的内容）和它的文件。当另一个已安装的能力包也有其中某个挂载，或者有位于其中的挂载时，会被拒绝：请先移除那个能力包。它自己的某个挂载若位于另一个能力包的挂载之中，或包含另一个能力包的挂载，则保留不删。安装脚本添加的系统软件包会保留：如果没有其他程序需要，请自行移除。
- **审计**：`lanting pack` 在写入或删除能力包的记录之后，把它安装、升级或移除的每个能力包记入网关的审计日志：`pack.installed`、`pack.updated`（另一个版本，或同一版本的另一个安装包）和 `pack.removed`。它像 `lanting user` 一样直接写入网关的数据库，找数据库的办法也相同，所以这些是网关自己的事件，不属于任何团队或 Agent，运维者在[审计日志](dashboard.md#the-gateways-audit-log)页面上查看；它们不是哪位登录的人做的，因此记在网关的第一个用户名下，并标注 `on_host`。`details` 中有 `pack`、`version`（以及 `from`，升级前的版本）、安装包的 `sha256`、`source`、`signature` 和 `installed_by`，与记录中的一致；移除时还有 `removed_by`，即运行 `sudo` 的用户。数据库打不开或写不进（比如这台机器上还没有设置网关）时会给出警告，能力包照样安装、升级或移除。不经 `lanting pack` 改动的记录不会记入审计日志。

同一时间只有一个 `lanting pack` 修改能力包：它持有 `/var/lib/lanting/packs/.lanting-pack.flock` 上的锁，另一个最多等待两秒，然后被拒绝。为 Agent 启用能力包时，网关在读取该能力包的记录和技能的那一刻也以共享方式持有同一把锁；`lanting pack` 同样会等它。

## 已安装的能力包
<a id="installed-packs"></a>

网关在启动时读取 `/etc/lanting/packs` 中的记录，每当有记录被添加、修改或删除时再次读取：已安装的能力包作用于安装之后启动的 Agent，无需重启网关。正在运行的 Agent 保留它启动时的挂载，直到它被重启。网关会在日志中记下它发现的每个已安装、已更新或已移除的能力包；审计日志由 `lanting pack` 记下（见[上文](#installing-a-pack)）。

- 只读取这样的记录：它是 root 所有、其他人不能写入的普通文件，所在目录是 root 所有、其他人不能在其中写入的目录，文件名是它所记录的能力包的名字（`browser` 的记录是 `browser.toml`），并且通过检查；其他记录都会被忽略，并在网关的日志中给出警告。
- 每个已安装能力包的 `[[mounts]]` 都出现在每个 Agent 的沙箱中，与 `[[extra_mounts]]` 并列，只读，位于清单给出的路径。Agent 启动时，每个挂载都会沿途解析所有符号链接（视频能力包的 `/opt/lanting/ffmpeg` 就是一个），解析结果必须仍是 `/opt/lanting` 或 `/usr/share/lanting` 下的目录。路径（以及符号链接的目标）从 `/` 起经过的每一级目录，以及解析结果本身，都必须归 root 所有且其他人不能写入（组和其他用户都不可写）：能写入其中任何一个目录的其他人都能让挂载指向任意位置。解析到其他地方或未通过这些检查的挂载会被拒绝，不存在的会被略过；Agent 在没有它的情况下启动，网关日志会说明原因，在原因改变之前只说一次。`[[extra_mounts]]` 指定了相同路径时，使用 config.toml 中的那一项。
- 这些检查在 Agent 启动时进行；沙箱稍后绑定该路径时会再次跟随其中的链接。在这之间能修改链接或沿途目录的人仍可能让挂载指向别处，但通过这些检查之后，只有 root 能写入其中任何一个。
- config.toml 的 `[[tmpfs_mounts]]` 设置了的 tmpfs 挂载按其设置使用，与挂载一样以 config.toml 为准：在同一路径上要求更大空间的能力包得不到它，网关日志会写明该能力包和两个大小。config.toml 中的 `size_mb = 0` 是内核默认值（宿主机内存的一半），与其他大小一样是 config.toml 的选择。config.toml 未设置的路径得到一个挂载，大小取已安装能力包所要求的最大值；能力包不能要求 0。

`lanting doctor` 列出已安装的能力包，以及每个是否经过签名，并标出网关忽略的记录和 Agent 启动时会缺少的挂载：区分不存在的（重新安装该能力包）和被拒绝的（检查其链接指向哪里，以及沿途目录归谁所有）。

## 为 Agent 启用能力包
<a id="enabling-a-pack-for-an-agent"></a>

已安装能力包的挂载出现在每个 Agent 的沙箱中；它的技能、限额和 MCP 服务器只有在为某个 Agent 启用之后才属于这个 Agent。只有网关的运维者能启用和停用能力包，在仪表盘上或通过 [API](#api) 进行；启用不会安装任何东西。开启 `trust_header` 时没有人是运维者，因此也没有人能启用。

为 Agent 启用能力包时：

- **放入技能**：从 `/var/lib/lanting/packs/<name>/` 复制到 Agent 的工作区，与 Agent 自己的技能一样归 Agent 所有：只有一个技能的能力包放在 `skills/<pack>/`；有多个技能的，各自放在 `skills/<pack>-<directory>/`，以技能所在的目录（或其 `SKILL.md` 所在的目录）命名（位于能力包顶层的 `SKILL.md` 放在 `skills/<pack>/`）。清单中写成 `SKILL.md` 的技能就是这一个文件，不含它旁边的文件。能力包的文件以 root 身份逐级读取，不跟随任何链接：技能中任何位置的符号链接、设备、FIFO 或套接字，沿途有 root 以外的人可以写入的目录，或者技能中没有可读的 `SKILL.md`，都会使整个能力包被拒绝，什么都不放入。每个文件都必须归 root 所有、其他人不能写入，沿途每一级目录也一样。能力包的记录和文件是在以共享方式持有 `lanting pack` 的锁时读取的：正在安装、更新或移除能力包的 `lanting pack` 最多等待两秒，它运行期间启用会被拒绝（409），所以放入的技能一定是记录所写的那个版本。`skills/` 中已有内容的文件夹保持原样、不被覆盖，返回结果中会说明；停用时也不动它。工作区中的链接一律不跟随。如果技能放入之后启用失败（例如 Agent 的配置无法写入），它放入的文件夹会被直接删除而不是归档：其中没有任何东西属于 Agent。
- **提高限额**：在 Agent 自己的策略中，把低于能力包最低要求的限额（`memory_mb`、`pids_max`）提高到该要求；不限（0）仍为不限。哪些限额偏低，是按写入那一刻 Agent 的配置算出的（Agent 自己的策略没有设置的限额取所有者的），所以在此期间对它的修改（`PATCH /agents/{id}`、它的 MCP 设置）都会保留：期间被调得更高的限额不会被调低。Agent 受其所有者角色约束时（开启 `trust_header` 时所有人的 Agent，否则是运维者以外所有人的 Agent），超过角色允许值的最低要求会被拒绝，并说明是哪个角色（所有者在 Agent 所属团队中的角色、所有者的各个角色，或不属于任何团队的所有者的默认值）以及它允许多少：请先在该角色中提高限额。角色始终是上限。超过 `[agents] memory_total_mb`（所有 Agent 合计的内存上限）的 `memory_mb` 也会被拒绝。
- **给它能力包的 MCP 服务器**：这些服务器不写入任何地方，既不写入 Agent 自己的策略，也不写入别处。每次解析 Agent 的策略时，都会加入为它启用的能力包的服务器。Agent 启动时，用的是确定它的挂载时已安装的能力包，交给启动器的和告诉运行时的是同一份，所以它运行的服务器就是它挂载的能力包文件里的那些。网关每次做检查时，用的是当时已安装的清单。因此能力包更新后，Agent 要到下次启动才得到新的服务器：`lanting pack update` 和 `lanting pack remove` 不会重启任何 Agent，正在运行的 Agent 保留它启动时的服务器和挂载，直到它被重启，而在此期间网关对它的检查已按新的清单进行。从宿主机上移除的能力包，从 Agent 下次启动起不再给出任何服务器；停用后的能力包从此不再给出（停用会重启 Agent）；所有者策略不再给的服务器，Agent 也随之没有了，因为所有者的东西不会被复制进 Agent 自己的策略。Agent 已有同名服务器（它自己的，或所有者的）、且运行方式与能力包的相同时，运行的是已有的那个；除非它是 Agent 自己的条目，否则所有者聊天记录是关闭的。Agent 自己的 MCP 设置中有同名、但运行方式与能力包的不同（二进制、参数、环境变量和路径不同，所有者聊天记录不计）的服务器时会被拒绝（请先改名或移除）；为它启用的另一个能力包中有同名但运行方式不同的服务器时也会被拒绝；Agent 不受所有者角色约束、且它自己的 MCP 设置没有列出任何服务器时，所有者策略中有同名但运行方式不同的服务器，同样会被拒绝（请先在所有者的角色中改名或移除）。之后在 Agent 的 MCP 设置中添加与能力包某个服务器同名、但运行方式不同的服务器，也会被拒绝（409，并说明是哪个能力包）；已有的保持不变。如果仍有服务器顶替了能力包的服务器（能力包更新了，或所有者的角色改了），能力包页面会为每个 Agent 说明。无论清单怎么写，能力包的每个服务器都在关闭所有者聊天记录的状态下运行：只有 Agent 的所有者能在 Agent 的 MCP 设置中写一个同名条目来打开，此后它按那里写的方式运行；启用从不写这样的条目。能力包的服务器只在 MCP 打开时运行，因此 MCP 关闭时（也只在关闭时）启用会在 Agent 自己的策略中打开它（`can_use_mcp`），返回结果会说明。Agent 受其所有者角色约束时，与 Agent 自己的服务器一样（见 [MCP 服务器](mcp.md)），能力包的服务器只有在角色列出了同名、打开、且运行方式与能力包相同（所有者聊天记录不计）的服务器时才运行：角色关闭了 MCP，或者没有这样列出能力包的某个服务器，都会被拒绝，并说明是哪个角色、哪些服务器，请先在该角色中打开 MCP 或列出这些服务器；角色日后不再这样列出的服务器，Agent 也就不再运行。
- **重启 Agent**：如果它正在运行；已停止的 Agent 在下次启动时得到这一切。
- **记录下来**：记在 Agent 的配置中（`packs`）：能力包的版本、启用的时间和人、是否打开了 MCP，以及它放入的 `skills/` 文件夹，停用时把它们移出。只有启用和停用会写入它：`PATCH /agents/{id}` 拒绝写入。审计为 `pack.enabled`，附带所做的事。

停用时，把启用放入的 `skills/` 文件夹移出 `skills/`（移到 `.archive/`，与在仪表盘上移除的技能一样），把该能力包从 Agent 的配置中去掉，于是它的 MCP 服务器不再属于这个 Agent；Agent 自己的策略保持原样，限额和 `can_use_mcp` 也不变（启用时打开的 MCP 保持打开时，返回结果会说明；Agent 的所有者可在 Agent 的 MCP 设置中关闭），Agent 正在运行时将其重启，并审计为 `pack.disabled`。

为 Agent 启用期间被从宿主机上移除的能力包会被列为缺失，不再给这些 Agent 任何 MCP 服务器；它的技能留在各工作区中，直到停用为止，停用不需要该能力包的任何东西。

**设置。** 能力包的 `[[settings]]` 属于整个网关，在能力包页面上编辑：只接受清单声明的设置，每个的值必须符合其类型，`int` 还必须在 `min` 与 `max` 之间；`string` 是一行可打印文本，不能含换行、NUL 或其他控制字符，开头和结尾也不能有空格。设置文件每行一个 `name=value`，名字和值都会去掉两端空白。它不是 shell 文件：能力包的工具应逐行读取，绝不能 `source` 它，因为值按原样取用，引号和 `$` 也不例外。空行和以 `#` 开头的行保持原样，`export name=value` 这样的行也保持原样，它不设置任何东西；文件开头的字节顺序标记（BOM）不算第一个名字的一部分。设置给定值的行会被修改（同一个名字出现多次时每一行都改），其他每一行保持原样；没有任何行设置的设置会添加到末尾，行尾与文件第一行相同（`\r\n` 或 `\n`）。文件写成旁边的一个新文件，属主、属组和权限位与原文件相同（新建的文件归 root 所有，权限 0644），再重命名覆盖原文件，并把这次重命名写入磁盘；沿途每一级目录和文件本身都不跟随链接打开。能力包的工具在下一条命令时读取它。写入时以共享方式持有 `lanting pack` 的锁，与启用时读取能力包文件一样：正在安装、更新或移除能力包的 `lanting pack` 最多等待两秒，它运行期间写入会被拒绝（409）。所以更新（在运行能力包的安装脚本之前读取设置文件，之后再写回）绝不会把它读到的内容写回去、覆盖期间设置的值。能力包的记录在锁内重新读取，设置按此时的清单检查：网关上次读取记录之后能力包被更新或重新安装的，会被拒绝（409，请重新查看它的设置）；已被移除的返回 404。审计为 `pack.settings.changed`，只记下被设置的设置名，绝不记录它们的值。

### 网络访问
<a id="network-access"></a>

清单中有 `network = true` 的能力包，其工具在 Agent 的沙箱中运行，使用 Agent 自己的[网络访问](security.md#security-model)，由它的角色和设置决定：

- **没有**：工具无法联网。浏览器能启动，但每个页面都以 `net::ERR_INTERNET_DISCONNECTED` 失败。Agent 的所有者在 Agent 设置的**网络访问**（`#web-access`）中开启它，Agent 重启后生效。所有者没有允许联网的角色时，要先修改其角色，或为其分配一个允许联网的角色。
- **允许的域名，经由出站代理**：每个新域名都要等所有者在聊天中答复，而一个网页可能用到好几个域名。所有者可以在同一处提前允许域名。
- **所有公网地址**：无需改动。

启用前和启用期间，仪表盘都会说明属于哪一种，[API](#api) 也一样（`network`）。没有网络访问不会让启用被拒绝，启用也从不改变网络访问：这始终由所有者决定。`web_fetch` 和 `web_search` 能用并不说明 Agent 能联网，因为它们由网关替 Agent 运行。

退回到 0.4.4 或更早版本的网关读不了带有 `network = true` 的能力包的记录：该能力包不再生效，那里的 `lanting pack` 也会拒绝更新、重新安装或移除它，直到兰亭再次升级。要在旧版兰亭上继续使用这样的能力包，请在退回之前先移除它，退回之后再安装不带这个键的版本。

### 在仪表盘上
<a id="on-the-dashboard"></a>

运维者的 **能力包** 页面（`/packs`，在侧边栏的 **管理** 列表中）列出每个已安装的能力包：描述、版本、来源以及签名是否通过验证（用 `--unsigned-ok` 安装的标为 **未验证**，因为无法说明它是谁做的）、它放进每个 Agent 沙箱的内容和为 Agent 启用后给它的内容、它的设置（在这里编辑，发送前按类型和范围检查；409 表示宿主机上正在修改能力包，或者本页读取之后它被升级了，并提供重新查看）、为之启用了它的 Agent（标出启用时版本较旧的，以及不为某个 Agent 运行的能力包 MCP 服务器和原因），以及为 Agent 启用了、但已不再安装的能力包。每天检查找到的更新发布版，会连同安装它的命令一起显示。这个页面不安装、不升级也不移除任何东西：它给出由 IT 在服务器上运行的 `sudo lanting pack` 命令。

Agent 的设置页有一个 **能力包** 面板（在 **更多** 下；`#packs`）。运维者在这里启用和停用能力包：启用前，确认框根据 `GET /agents/{id}/packs/{name}` 列出将要发生的变化（技能放入的文件夹、每个被提高的限额从多少到多少、是否打开 MCP、给它的服务器以及得不到所有者聊天的服务器、Agent 是否会重启）；所有者的角色或 `[agents] memory_total_mb` 不允许的能力包，或者被同名 MCP 服务器挡住的能力包，会在询问之前就被拒绝，并用仪表盘的语言说明原因和需要先修改什么（角色在团队页上修改）。启用之后，按返回结果显示实际做了什么。其他人在这里只能看到为该 Agent 启用的能力包，以及只有运维者能启用的说明。Agent 的 MCP 设置以只读方式列出它的能力包给它的服务器，每个注明所属能力包，以及不运行时的原因（`GET /agents/{id}/mcp` 以 `packs` 返回它们：`name`、`pack`、`chats`、Agent 自己的同名条目代替它运行时的 `own`，以及 `off`）。

### API
<a id="api"></a>

全部只有运维者可用；其他人得到 403。

| 请求 | 说明 |
|------|------|
| `GET /settings/packs` | `packs`：每个已安装能力包的 `name`、`version`、`description`（`en`、`zh`）、`source`、`signature`、`installed_at`、`installed_by`、`limits`、`skills`、`mounts`、`tmpfs`、`network`（能力包的工具是否需要联网）、`mcp_servers`（希望获得所有者聊天记录的带有 `chats`）、`settings`（按清单声明，附带 `value`，即能力包工具实际使用的值；文件给出的值合法时 `set` 为真）、`settings_problems`（无法读取的设置文件），以及 `agents`，即为之启用了它的 Agent（附带启用时的 `version`；与已安装版本不同时 `outdated` 为真；`mcp_servers_off`，按此刻解析的策略，不为该 Agent 运行的能力包服务器，附原因，例如有另一个同名服务器顶替它运行；`network`，见下文）。`newer`：网关最近一次检查发布版时（每天一次，以及运维者在设置页上检查更新时，除非刚刚检查过）找到的、从发布版安装的能力包的更新发布版（tag），没有时为 `null`（`update_check = false` 时以及从文件安装的能力包总是 `null`）；由 `lanting pack update` 在宿主机上安装。`missing`：为 Agent 启用了、但已不再安装的能力包，以及这些 Agent。 |
| `PUT /settings/packs/{name}/settings` | 一个由设置及其值组成的 JSON 对象，例如 `{"max_browsers": 3}`；其他设置保持不变。返回与 `GET` 相同形式的该能力包。清单未声明的设置或它不能接受的值返回 400；无法写入的文件、`lanting pack` 正在修改能力包，或者网关上次读取记录之后能力包被更新，返回 409。 |
| `GET /agents/{id}/packs/{name}` | 启用会做什么：按启用时的方式计算，但不写入任何东西。`skills`（技能将放入的 `skills/` 文件夹）、`limits`（`limit`、`from`、`to`）、`mcp_turned_on`、`mcp_servers`（能力包的服务器）、`kept_mcp_servers`、`chats_off`、`restarts`（Agent 正在运行，启用会重启它）、`network`（见下文），以及 `refused`：为 `null`，或者启用此刻会返回的 `refusal`（见 `PUT`）。能力包已经为该 Agent 启用时 `enabled` 为 `true`。没有安装时返回 404。 |
| `PUT /agents/{id}/packs/{name}` | 启用。返回所做的事：放入的 `skills`、`kept_skills`、提高的 `limits`（`limit`、`from`、`to`）、`mcp_servers`（为该 Agent 运行的能力包服务器）、`kept_mcp_servers`（Agent 自己的 MCP 设置中已按能力包的方式定义、按那里写的方式运行的服务器）、`mcp_turned_on`（MCP 原先对该 Agent 关闭，现已打开）、`chats_off`（希望获得所有者聊天记录、但没有获得的服务器）、`mcp_servers_off`（不运行的能力包服务器，附原因）、`network`（见下文），以及 `restart`（`restarted`，无法重启时附 `error`）。能力包已经启用时 `changed` 为 `false`，什么都不做；没有安装时返回 404。最低要求超过角色限额或 `memory_total_mb`，或者角色关闭了 MCP、没有按能力包的方式列出它的某个服务器，返回 403；技能无法放入、`lanting pack` 正在修改能力包，或者有同名但不属于该能力包的 MCP 服务器（Agent 自己的、为它启用的另一个能力包的，或者所有者策略中、对该 Agent 生效的），返回 409。被拒绝（403 或 409）时，返回的 `error` 旁还有 `refusal`：`status`、`error`（英文原因，不带 `forbidden: ` 或 `conflict: `）、`pack`，以及 `reason`，其中 `kind` 说明原因，并附有客户端用自己的语言表述所需的内容：`role_limit`（`holder`，以及 `limits`：`limit`、`needed`、`allowed`）、`role_mcp_off`（`holder`）、`role_server_missing`（`holder`、`servers`）、`total_memory`（`needed` 和 `allowed`，单位 MB）、`own_servers_unreadable`、`own_server_differs`（`server`）、`other_pack_server`（`other`、`server`）、`owner_server_differs`（`server`）、`pack_busy`（`lanting pack` 持有锁）、`files_unreadable` 和 `skills_not_placed`。`holder` 是让 Agent 受所有者角色约束的那一方：`role`（`role`，以及 `team`，读不到时为 `null`）、`roles`（`roles`：`role`、`team`；用于不属于任何团队的 Agent，取其中最大者）、`no_team`、`left_team` 或 `unknown`。以后的版本可能增加新的 `kind`，不认识的客户端显示 `error` 即可。 |
| `DELETE /agents/{id}/packs/{name}` | 停用。返回移出的 `skills`、`skills_gone`（已经不在的）、`mcp_left_on`（启用时打开的 MCP 保持打开）和 `restart`。该能力包没有为这个 Agent 启用时返回 404。 |

Agent 的 `network` 只针对工具需要联网的能力包，其他能力包为 `null`：`access` 为 `off`、`allowlist`（允许的域名，经由出站代理）或 `all`（所有公网地址），按此刻解析的策略得出，已计入所有者角色的限制，Agent 下次启动时以此为准；`permitted` 在网络访问关闭且所有者因角色限制或没有角色而不能开启时为 `false`。Agent 的所有者不一定是运维者，可以从 `GET /agents/{id}/web` 的 `network_packs` 得到为该 Agent 启用的、需要联网的能力包名称。
