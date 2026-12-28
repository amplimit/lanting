// bench/lib.mjs - gateway client and host measurements for bench/run.mjs.
import { readFileSync, readdirSync } from "node:fs";

export const GW = process.env.LANTING_GATEWAY ?? "http://127.0.0.1:8080";
const CG = "/sys/fs/cgroup/lanting";
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const read = (p) => { try { return readFileSync(p, "utf8"); } catch { return ""; } };

export async function api(method, path, body) {
  const r = await fetch(GW + path, {
    method,
    headers: body ? { "content-type": "application/json" } : {},
    body: body ? JSON.stringify(body) : undefined,
  });
  const text = await r.text();
  if (!r.ok) throw new Error(`${method} ${path}: ${r.status} ${text.slice(0, 300)}`);
  try { return JSON.parse(text); } catch { return text; }
}

export async function startAgent(name, limits) {
  const a = await api("POST", "/agents", { name });
  if (limits) {
    const policy = { ...(a.config?.policy ?? {}), resource_limits: limits };
    await api("PATCH", `/agents/${a.id}`, { config: { policy } });
  }
  await api("POST", `/agents/${a.id}/start`);
  for (let i = 0; i < 240; i++) {
    if ((await api("GET", `/agents/${a.id}`)).connected) return a.id;
    await sleep(250);
  }
  throw new Error(`agent ${name} never connected`);
}

export class Chat {
  static async open(agent, token) {
    const c = new Chat();
    c.ws = new WebSocket(`${GW.replace("http", "ws")}/ws/chat/${agent}?token=${token}`, { headers: { origin: "http://localhost:3000" } });
    c.steps = [];
    c.ws.onmessage = (e) => {
      const m = JSON.parse(e.data);
      if (m.type === "agent_message" && !m.broadcast) c.finish?.({ reply: m.content });
      else if (m.type === "error") c.finish?.({ error: m.message });
      else if (m.type === "approval") c.finish?.({ error: `approval asked: ${m.reason}` });
    };
    c.ws.onclose = () => c.finish?.({ error: "socket closed" });
    await new Promise((ok, no) => { c.ws.onopen = ok; c.ws.onerror = () => no(new Error("ws refused")); });
    return c;
  }
  // Runs shell commands through the agent; resolves with the whole time.
  run(commands, timeout = 240_000) {
    const at = performance.now();
    const mark = Buffer.from(JSON.stringify(commands)).toString("base64");
    return new Promise((resolve) => {
      const end = (r) => { clearTimeout(t); this.finish = null; resolve({ ...r, ms: performance.now() - at }); };
      const t = setTimeout(() => end({ error: "timeout" }), timeout);
      this.finish = end;
      this.ws.send(JSON.stringify({ type: "send", content: `BENCH[${mark}]BENCH` }));
    });
  }
  close() { this.ws.onclose = null; this.ws.close(); }
}

const mb = (n) => Math.round(n / 1048576);
const field = (text, key) => Number(text.match(new RegExp(`^${key}\\s+(\\d+)`, "m"))?.[1] ?? 0);

export function sample() {
  const stat = read(`${CG}/memory.stat`);
  const events = read(`${CG}/memory.events`);
  const info = read("/proc/meminfo");
  let gateway = 0;
  for (const p of readdirSync("/proc")) {
    if (!/^\d+$/.test(p) || read(`/proc/${p}/comm`).trim() !== "lanting-gateway") continue;
    gateway += Number(read(`/proc/${p}/status`).match(/^VmRSS:\s+(\d+)/m)?.[1] ?? 0) * 1024;
  }
  const psi = (f) => Number(read(f).match(/^some avg10=([\d.]+)/m)?.[1] ?? 0);
  return {
    agents_mb: mb(Number(read(`${CG}/memory.current`))),
    // What cannot be dropped: anonymous and shared memory, kernel.
    agents_hard_mb: mb(field(stat, "anon") + field(stat, "shmem") + field(stat, "kernel")),
    oom_kills: agentOoms(),
    cap_hits: field(events, "max"),
    gateway_mb: mb(gateway),
    host_avail_mb: Math.round(Number(info.match(/^MemAvailable:\s+(\d+)/m)?.[1] ?? 0) / 1024),
    psi_cpu: psi("/proc/pressure/cpu"),
    psi_mem: psi("/proc/pressure/memory"),
  };
}
// memory.events counts the whole subtree.
function agentOoms() { return field(read(`${CG}/memory.events`), "oom_kill"); }

// Busy share of the cores in `cpus` between two calls.
export function cpuTimes(cpus) {
  let busy = 0, total = 0;
  for (const line of read("/proc/stat").split("\n")) {
    const m = line.match(/^cpu(\d+)\s+(.*)/);
    if (!m || !cpus.includes(Number(m[1]))) continue;
    const v = m[2].split(" ").map(Number).slice(0, 8);
    const sum = v.reduce((a, b) => a + b, 0);
    total += sum; busy += sum - v[3] - v[4];
  }
  return { busy, total };
}
export const cpuShare = (a, b) => Math.round((1000 * (b.busy - a.busy)) / Math.max(1, b.total - a.total)) / 10;
export function pct(list, p) {
  if (!list.length) return null;
  const s = [...list].sort((a, b) => a - b);
  return Math.round(s[Math.min(s.length - 1, Math.ceil((p / 100) * s.length) - 1)]);
}
