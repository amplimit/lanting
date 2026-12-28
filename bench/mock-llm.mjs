// bench/mock-llm.mjs - a mock of the Anthropic Messages API for load tests.
//
// It answers after a fixed delay and is steered by the user's message: the
// newest message with `BENCH[<base64 JSON array of shell commands>]BENCH`
// makes it call the agent's `shell` tool with each command in turn, then
// answer "done". Anything else (chat titles, ...) gets a short text.
//
// Env: MOCK_PORT (18090), MOCK_DELAY_MS (1500).
import { createServer } from "node:http";

const PORT = Number(process.env.MOCK_PORT ?? 18090);
const DELAY = Number(process.env.MOCK_DELAY_MS ?? 1500);
const MARK = /BENCH\[([A-Za-z0-9+/=]+)\]BENCH/;
let calls = 0;

const textOf = (c) =>
  typeof c === "string" ? c : (c ?? []).filter((b) => b.type === "text").map((b) => b.text).join("\n");

export function decide(request) {
  const messages = request.messages ?? [];
  if (!request.tools?.some((t) => t.name === "shell")) return { text: "Bench chat" };
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i].role !== "user") continue;
    const mark = textOf(messages[i].content).match(MARK);
    if (!mark) continue;
    const steps = JSON.parse(Buffer.from(mark[1], "base64").toString("utf8"));
    const done = messages.slice(i + 1).filter((m) => m.role === "assistant").length;
    return done < steps.length ? { command: steps[done] } : { text: "done" };
  }
  return { text: "ok" };
}

const server = createServer((req, res) => {
  const chunks = [];
  req.on("data", (c) => chunks.push(c));
  req.on("end", () => {
    if (req.method === "GET") return res.end(JSON.stringify({ calls }));
    let request;
    try {
      request = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    } catch {
      return res.writeHead(400).end();
    }
    const n = ++calls;
    const act = decide(request);
    setTimeout(() => {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          id: `msg_mock_${n}`,
          type: "message",
          role: "assistant",
          model: request.model,
          content: act.command
            ? [{ type: "tool_use", id: `toolu_mock_${n}`, name: "shell", input: { command: act.command, timeout_seconds: 120 } }]
            : [{ type: "text", text: act.text }],
          stop_reason: act.command ? "tool_use" : "end_turn",
          stop_sequence: null,
          usage: { input_tokens: 12, output_tokens: 7 },
        }),
      );
    }, DELAY);
  });
});
// Node closes idle connections after 5 s, which would fail the gateway's
// next call on one of them: a fault of the mock, not of Lanting.
server.keepAliveTimeout = 600_000;
server.listen(PORT, "127.0.0.1", () => console.error(`mock LLM on ${PORT}, ${DELAY} ms`));
