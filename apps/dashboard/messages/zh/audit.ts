import type { Dictionary } from "@/messages";

const audit = {
  filter: "筛选：",
  all: "（全部）",
  address: "地址：",
  addressPlaceholder: "IP 地址，或它的开头",
  sameAddress: "查看来自这个地址的记录",
  noEntries: "没有记录。",
  someone: "{id}…",
  by: "操作者 {user}",
  byAgent: "操作者 {user} · Agent {agent}…",
  details: "详情",
  loading: "加载中…",
  loadOlder: "加载更早的记录",
} as const satisfies Dictionary["audit"];

export default audit;
