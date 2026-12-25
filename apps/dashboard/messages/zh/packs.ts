import type { Dictionary } from "@/messages";

const packs = {
  title: "能力包",
  intro:
    "能力包为 Agent 提供兰亭没有内置的能力，例如浏览器。它们在服务器上用 <code>lanting pack</code> 安装，从不在这里安装。这里显示装了什么、可以修改能力包的设置，并查看哪些 Agent 在用它；为某个 Agent 启用能力包，在该 Agent 的设置页上进行。",
  loading: "加载中…",
  loadFailed: "无法读取能力包：{why}",
  notOperator: "只有网关的运维者能查看能力包。",
  retry: "重试",
  none: "这个网关上还没有安装任何能力包。",
  version: "版本 {version}",
  signature: {
    verified: "签名已验证",
    verifiedDetail: "它的签名能用兰亭自带的密钥（<code>{key}</code>）验证：它就是发布出来的那个文件。",
    unsigned: "未验证",
    unsignedDetail:
      "安装时没有可验证的签名（<code>--unsigned-ok</code>）：无法说明它是谁做的，也无法说明它就是发布出来的那个文件。安装它的人为它作了担保。",
  },
  newer: "{version} 已发布",
  newerBody:
    "这个能力包的 {version} 已发布。由 IT 在服务器上升级；已启用它的 Agent 会保留启用时那个版本的技能，直到为它们停用后再启用。",
  facts: {
    from: "来源",
    release: "{repository} 的发布版 <link>{tag}</link>",
    file: "文件 <code>{path}</code>，不是 Amplimit 的发布版",
    installed: "安装",
    installedBy: "{when}，由 {who}",
  },
  sandbox: {
    title: "每个 Agent 的沙箱中",
    body: "无论是否为该 Agent 启用，都以只读方式存在。",
    mount: "<code>{path}</code>",
    tmpfs: "<code>{path}</code>，最多占用 {size, number} MB 内存",
    none: "没有。",
  },
  enabled: {
    title: "为 Agent 启用后",
    memory: "内存至少 {mb, number} MB",
    pids: "至少 {count, number} 个进程",
    skill: "技能 <code>{path}</code>",
    server: "MCP 服务器 <code>{name}</code>",
    serverChats:
      "MCP 服务器 <code>{name}</code>，它希望读取所有者的聊天：只有 Agent 的所有者能在该 Agent 的 MCP 设置中开启",
    none: "没有更多。",
  },
  settings: {
    title: "设置",
    body: "作用于整个网关。写入每项设置指定的文件；能力包的工具在下一条命令时读取。",
    fromFile: "已在 <code>{file}</code> 中设置",
    fromDefault: "默认值 {value}",
    range: "{min, number} 到 {max, number}",
    min: "{min, number} 或更多",
    max: "最多 {max, number}",
    on: "开",
    off: "关",
    notWhole: "请填写整数。",
    outOfRange: "请填写 {min, number} 到 {max, number}。",
    belowMin: "请填写 {min, number} 或更多。",
    aboveMax: "最多 {max, number}。",
    badText: "只能写一行，开头和结尾不能有空格。",
    save: "保存",
    saving: "保存中…",
    unchanged: "还没有改动。",
    saved: "已保存。能力包的工具在下一条命令时读取新值。",
    notSaved: "没有保存。",
    conflict: "网关没有写入：{why}",
    conflictHint:
      "可能是服务器上的 <code>lanting pack</code> 正在修改能力包，或者这个能力包在本页读取之后被升级了。请重新查看它的设置，再保存。",
    lookAgain: "重新查看",
    problems: "有一个设置文件无法读取：{why}",
  },
  agents: {
    title: "已启用它的 Agent",
    none: "还没有为任何 Agent 启用。请在 Agent 的设置页上启用。",
    open: "{name} 的能力包",
    enabledAt: "启用于 {version}，{when}",
    outdated: "技能较旧",
    outdatedBody: "启用时是 {version}：在为该 Agent 停用后再启用之前，它的技能都是那个版本的。",
    serverOff: "<code>{name}</code> 没有运行：{why}",
  },
  server: {
    title: "在服务器上",
    body: "由 IT 在网关所在的主机上运行。网关无需重启就能看到结果。",
    update: "把这个能力包升级到最新发布版",
    reinstall: "安装它的更新版本的文件",
    remove: "移除它：它的文件和挂载；它的安装程序装的系统软件包会保留",
  },
  missing: {
    title: "已不再安装",
    body: "仍为这些 Agent 启用：这样的能力包不再给它们任何 MCP 服务器，它的技能留在它们的工作区中，直到在各 Agent 的设置页上停用。",
    pack: "{name} 能力包",
  },
  install: {
    title: "安装、升级与移除",
    body: "能力包的安装程序在服务器上以 root 身份运行，可能会安装系统软件包，它的文件也会出现在每个 Agent 的沙箱中。所以安装不是这里的一个按钮：应当由能判断它是否安全、是否适合公司的人来做，例如 IT，或公司信任、可以操作服务器的 AI。",
    signed:
      "Amplimit 的能力包（browser、video、semantic）按名称从它们的发布版安装，并检查签名。其他来源的文件只有加上 <code>--unsigned-ok</code> 才会安装，并在这里显示为未验证。",
    commandsLabel: "安装、升级与移除能力包的命令",
    official: "Amplimit 的能力包，最新发布版",
    file: "其他来源的能力包文件",
    list: "已安装的能力包，以及更新的发布版",
    updateAll: "把每个从发布版安装的能力包升级到最新",
    remove: "移除一个能力包",
  },
} as const satisfies Dictionary["packs"];

export default packs;
