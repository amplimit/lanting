// bench/run.mjs - how many chats and browsers one Lanting host carries.
//
//   node bench/run.mjs chat 10,25,50     chats at once, one agent each
//   node bench/run.mjs browser 1,2,4,8   browsers at once, one agent each
//
// The model is bench/mock-llm.mjs, so every figure is Lanting's and the
// tools' own. Results: JSON lines in $BENCH_OUT, and a table on stdout.
import { appendFileSync, readFileSync } from "node:fs";
import { Chat, api, cpuShare, cpuTimes, pct, sample, sleep, startAgent } from "./lib.mjs";

const [mode, list] = process.argv.slice(2);
const levels = list.split(",").map(Number);
const DELAY = Number(process.env.MOCK_DELAY_MS ?? 1500);
const SECONDS = Number(process.env.BENCH_SECONDS ?? 40);
const CPUS = (process.env.BENCH_CPUS ?? "0,1,2,3").split(",").map(Number);
const PAGES = process.env.BENCH_PAGES ?? "/opt/lanting/playwright-cli/bench";
// Read as root: the workspaces of the agents.
const WORK = process.env.BENCH_WORKSPACES ?? "/root/.local/share/lanting/agents";
const token = (await api("GET", "/me")).ws_token;

const agents = [];
async function grow(n, limits) {
  while (agents.length < n) {
    const id = await startAgent(`bench-${mode}-${process.pid}-${agents.length + 1}`, limits);
    agents.push({ id, chat: await Chat.open(id, token) });
  }
}
function report(row) {
  const out = { tier: process.env.BENCH_TIER ?? "local", rep: process.env.BENCH_REP ?? "1", mode, ...row };
  if (process.env.BENCH_OUT) appendFileSync(process.env.BENCH_OUT, `${JSON.stringify(out)}\n`);
  console.log(JSON.stringify(out));
}

if (mode === "chat") {
  // A message: one shell command, then the reply; two model calls.
  for (const n of levels) {
    await grow(n);
    await sleep(3000);
    const idle = sample();
    const own = [], errors = [];
    const until = performance.now() + SECONDS * 1000;
    const before = cpuTimes(CPUS);
    await Promise.all(agents.map(async ({ chat }, i) => {
      await sleep((i * (2 * DELAY)) / n);
      while (performance.now() < until) {
        const r = await chat.run(["echo hello; ls"]);
        if (r.error || r.reply !== "done") errors.push(r.error ?? r.reply);
        else own.push(r.ms - 2 * DELAY);
        if (r.error) await sleep(1000);
      }
    }));
    const cpu = cpuShare(before, cpuTimes(CPUS));
    report({ n, idle_agents_mb: idle.agents_hard_mb, messages: own.length, own_p50_ms: pct(own, 50), own_p95_ms: pct(own, 95), errors: errors.length, error: errors[0]?.slice(0, 200), cpu_pct: cpu, ...sample() });
  }
} else {
  // Open a page, click in it, read it; keep the browser open.
  for (const page of (process.env.BENCH_PAGE ?? "light,heavy").split(",")) {
    let stop = false;
    for (const n of levels) {
      if (stop) break;
      await grow(n, { memory_mb: 1536, cpu_cores: 1, pids_max: 256 });
      await Promise.all(agents.map(({ chat }) => chat.run(["playwright-cli close || true"])));
      await sleep(2000);
      const base = sample();
      const before = cpuTimes(CPUS);
      const flow = [
        `playwright-cli open file://${PAGES}/${page}.html > open.txt 2>&1; tail -c 600 open.txt; grep -q READY open.txt || playwright-cli eval 'document.title'`,
        "playwright-cli click '#go' > click.txt 2>&1; playwright-cli eval 'document.title' | tee title.txt",
        "playwright-cli snapshot > snap.txt 2>&1; tail -c 200 snap.txt",
        "rm -f ok.txt; grep -q CLICKED title.txt && echo BENCH_OK > ok.txt; cat open.txt click.txt title.txt | tail -c 500 > last.txt",
      ];
      let peak = base;
      let on = true;
      const watch = (async () => { while (on) { const s = sample(); if (s.agents_hard_mb > peak.agents_hard_mb) peak = s; await sleep(250); } })();
      const results = await Promise.all(agents.slice(0, n).map(async ({ id, chat }) => {
        const r = await chat.run(flow);
        const file = (f) => { try { return readFileSync(`${WORK}/${id}/workspace/${f}`, "utf8"); } catch (e) { return String(e); } };
        const ok = file("ok.txt").startsWith("BENCH_OK");
        const last = ok ? "" : file("last.txt");
        return { ...r, ok, last };
      }));
      const cpu = cpuShare(before, cpuTimes(CPUS));
      await sleep(5000);
      on = false; await watch;
      const held = sample();
      const good = results.filter((r) => r.ok && !r.error);
      const own = good.map((r) => r.ms - 5 * DELAY);
      const bad = results.find((r) => !r.ok || r.error);
      report({ page, n, ok: good.length, own_p50_ms: pct(own, 50), own_p95_ms: pct(own, 95), cpu_pct: cpu, base_mb: base.agents_hard_mb, held_mb: held.agents_hard_mb, peak_mb: peak.agents_hard_mb, mb_per_browser: Math.round((held.agents_hard_mb - base.agents_hard_mb) / n), ooms: held.oom_kills - base.oom_kills, psi_mem: held.psi_mem, psi_cpu: peak.psi_cpu, gateway_mb: held.gateway_mb, host_avail_mb: held.host_avail_mb, error: bad ? `${bad.error ?? ""} ${bad.last}`.trim().slice(0, 400) : undefined });
      if (good.length < n) stop = true;
    }
  }
}
for (const { chat } of agents) chat.close();
for (const { id } of agents) await api("POST", `/agents/${id}/stop`).catch(() => {});
process.exit(0);
