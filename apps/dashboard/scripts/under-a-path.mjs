/**
 * Serves the export in `out/` as the gateway does, under a path and at the
 * root (the base path mark in each file replaced by the path, or by
 * nothing), opens `/settings` in headless Chrome, follows the sidebar's
 * link to `/usage`, and checks that the link of the page it is on is the
 * active one (issue #505). Next reads the base path back by its length
 * (`removeBasePath`); a build that folded the mark's length into a number
 * would leave no link active under a path.
 *
 * `node scripts/under-a-path.mjs` after `npm run build`; Chrome is
 * `google-chrome`, or the one `CHROME` names. No npm dependency: Node's
 * `http`, and Chrome's DevTools protocol over Node's own WebSocket.
 */

import { spawn } from "node:child_process";
import { mkdtemp, readFile, rm, stat } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import path from "node:path";

const MARK = "/__lanting_base_path__";
const OUT = path.resolve(import.meta.dirname, "..", "out");
const CHROME = process.env.CHROME || "google-chrome";
const WAIT_MS = 30_000;
const WHOLE_MS = 120_000;
const TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".txt": "text/plain; charset=utf-8",
  ".json": "application/json",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
  ".woff2": "font/woff2",
  ".webmanifest": "application/manifest+json",
};

async function file(name) {
  try {
    return (await stat(path.join(OUT, name))).isFile() ? name : null;
  } catch {
    return null;
  }
}

/** The file the gateway answers `rest` (the path without the base) with. */
async function lookup(rest) {
  const name = decodeURIComponent(rest).replace(/^\/+/, "");
  if (name.split("/").includes("..")) return null;
  const names = name === "" ? ["index.html"] : [name, `${name}.html`, `${name}/index.html`];
  for (const candidate of names) {
    if (await file(candidate)) return candidate;
  }
  return null;
}

/** Serves the export under `base`, as the gateway does. */
async function serve(base, outside) {
  const server = createServer(async (req, res) => {
    const { pathname } = new URL(req.url ?? "/", "http://127.0.0.1");
    const inside = base === "" || pathname === base || pathname.startsWith(`${base}/`);
    if (!inside) {
      if (pathname !== "/favicon.ico") outside.push(pathname);
      res.writeHead(404).end();
      return;
    }
    const rest = pathname.slice(base.length);
    if (rest.startsWith("/api/") || rest.startsWith("/ws/")) {
      res.writeHead(404, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: "no gateway here" }));
      return;
    }
    const found = await lookup(rest);
    const name = found ?? "404.html";
    const status = found ? 200 : 404;
    const data = (await readFile(path.join(OUT, name))).toString("latin1");
    const type = TYPES[path.extname(name)] ?? "application/octet-stream";
    res.writeHead(status, { "content-type": type, "cache-control": "no-store" });
    res.end(Buffer.from(data.replaceAll(MARK, base), "latin1"));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  return server;
}

/** Chrome, and when it says it, the address of its DevTools. */
function launch(profile) {
  const chrome = spawn(
    CHROME,
    [
      "--headless=new",
      "--no-sandbox",
      "--disable-gpu",
      "--no-first-run",
      "--no-default-browser-check",
      "--window-size=1280,900",
      `--user-data-dir=${profile}`,
      "--remote-debugging-port=0",
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  const devtools = new Promise((resolve, reject) => {
    let said = "";
    chrome.stderr.on("data", (chunk) => {
      said += chunk;
      const found = /DevTools listening on (ws:\/\/\S+)/.exec(said);
      if (found) resolve(new URL(found[1]));
    });
    chrome.on("error", reject);
    chrome.on("exit", (code) => reject(new Error(`Chrome exited (${code}): ${said}`)));
  });
  return { chrome, devtools };
}

/** A page of the browser, driven over the DevTools protocol. */
async function open(devtools) {
  const target = await fetch(`http://${devtools.host}/json/new?about:blank`, { method: "PUT" });
  const { webSocketDebuggerUrl } = await target.json();
  const socket = new WebSocket(webSocketDebuggerUrl);
  const waiting = new Map();
  let last = 0;
  socket.addEventListener("message", (event) => {
    const message = JSON.parse(event.data);
    const asked = waiting.get(message.id);
    if (!asked) return;
    waiting.delete(message.id);
    if (message.error) asked.reject(new Error(message.error.message));
    else asked.resolve(message.result);
  });
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve);
    socket.addEventListener("error", () => reject(new Error(`no DevTools at ${webSocketDebuggerUrl}`)));
  });
  const send = (method, params = {}) =>
    new Promise((resolve, reject) => {
      last += 1;
      waiting.set(last, { resolve, reject });
      socket.send(JSON.stringify({ id: last, method, params }));
    });
  const evaluate = async (expression) => {
    const { result, exceptionDetails } = await send("Runtime.evaluate", { expression, returnByValue: true });
    if (exceptionDetails) throw new Error(`${expression}: ${exceptionDetails.text}`);
    return result.value;
  };
  return { send, evaluate, close: () => socket.close() };
}

/** Waits until `expression` is true in the page. */
async function until(page, expression, what) {
  const end = Date.now() + WAIT_MS;
  while (Date.now() < end) {
    if (await page.evaluate(expression).catch(() => false)) return;
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  const active = await page.evaluate(
    `[location.pathname, [...document.querySelectorAll('aside nav a[aria-current="page"]')].map((a) => a.getAttribute("href"))]`,
  );
  throw new Error(`${what}: not within ${WAIT_MS / 1000} s (at ${JSON.stringify(active)})`);
}

async function check(page, base) {
  const outside = [];
  const server = await serve(base, outside);
  const origin = `http://127.0.0.1:${server.address().port}`;
  try {
    const link = (to) => `document.querySelector('aside nav a[href="${base}${to}"]')`;
    const active = (to) =>
      `(() => { const all = document.querySelectorAll('aside nav a[aria-current="page"]');` +
      ` return all.length === 1 && all[0].getAttribute("href") === "${base}${to}"; })()`;
    await page.send("Page.navigate", { url: `${origin}${base}/settings` });
    // Hydrated: React holds the link.
    await until(
      page,
      `(() => { const a = ${link("/usage")}; return !!a && Object.keys(a).some((k) => k.startsWith("__reactFiber")); })()`,
      `${base || "the root"}: the sidebar hydrated`,
    );
    await until(page, active("/settings"), `${base || "the root"}: the settings link active`);
    await page.evaluate(`${link("/usage")}.click()`);
    await until(
      page,
      `location.pathname === "${base}/usage" && ${active("/usage")}`,
      `${base || "the root"}: after following it, the usage link active`,
    );
    if (outside.length > 0) {
      throw new Error(`${base}: asked for what is not under it: ${[...new Set(outside)].join(", ")}`);
    }
    console.log(`${base || "the root"}: the active link follows the page`);
  } finally {
    server.close();
  }
}

if (!(await file("index.html"))) {
  console.error(`no export in ${OUT}: run npm run build first`);
  process.exit(1);
}
const profile = await mkdtemp(path.join(tmpdir(), "under-a-path-"));
let chrome;
setTimeout(() => {
  console.error(`not done within ${WHOLE_MS / 1000} s`);
  chrome?.kill();
  process.exit(1);
}, WHOLE_MS).unref();
let failed = false;
try {
  const launched = launch(profile);
  chrome = launched.chrome;
  const page = await open(await launched.devtools);
  for (const base of ["/schen", ""]) await check(page, base);
  page.close();
} catch (e) {
  console.error(e instanceof Error ? e.message : e);
  failed = true;
} finally {
  if (chrome) {
    chrome.removeAllListeners("exit");
    chrome.kill();
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  await rm(profile, { recursive: true, force: true }).catch(() => {});
}
process.exit(failed ? 1 : 0);
