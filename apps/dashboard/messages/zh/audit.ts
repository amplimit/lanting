import type { Dictionary } from "@/messages";

const audit = {
  filter: "筛选：",
  all: "（全部）",
  noEntries: "没有记录。",
  someone: "{id}…",
  by: "操作者 {user}",
  byAgent: "操作者 {user} · Agent {agent}…",
  details: "详情",
  loading: "加载中…",
  loadOlder: "加载更早的记录",
} as const satisfies Dictionary["audit"];

export default audit;
