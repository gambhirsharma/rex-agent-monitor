// Serves public/ with made-up agents, for screenshots and UI work without real data.
//   node scripts/demo-server.mjs   then open http://127.0.0.1:18799
import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { basename, extname, join } from "node:path";
import { fileURLToPath } from "node:url";

const PUBLIC = join(fileURLToPath(import.meta.url), "../../public");
const PORT = Number(process.env.PORT) || 18799;
const TYPES = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".png": "image/png", ".ico": "image/x-icon" };
const MIN = 60_000, HOUR = 60 * MIN, DAY = 24 * HOUR, MB = 1024;
const config = { enabled: true, idleHours: 4, dryRun: false, closeBlock: true, keepAlive: [] };

// [app, name, title, folder, session, window, MB, CPU%, state, idle minutes, tokens in/out/cache, model]
const AGENTS = [
  ["claude-code", "Claude Code", "Add dark mode to settings", "web-app", "Web", 1, 612, 34, "working", 0, [42_000, 18_400, 1_240_000], "claude-opus-5-6"],
  ["opencode", "opencode", "Fix flaky checkout test", "shop-api", "Backend", 2, 448, 12, "working", 0, [96_000, 9_100, 410_000], "claude-sonnet-5-6"],
  ["codex", "Codex", "Write the import guide", "docs-site", "Docs", 1, 316, 0.4, "idle", 48, null],
  ["kiro-cli", "Kiro CLI", "Plan the billing migration", "billing", "Backend", 3, 284, 0.2, "idle", 126, [31_000, 5_200, 88_000], "auto"],
  ["claude-code", "Claude Code", "Review the search ranking change", "search", "Web", 4, 241, 0.3, "idle", 214, [12_000, 7_700, 530_000], "claude-sonnet-5-6"],
];

function agents(now) {
  return AGENTS.map(([app, appName, title, dir, sess, win, mb, cpu, state, idle], i) => {
    const wobble = (n) => 1 + 0.06 * Math.sin((now / 2000 - n) / 9 + i) + 0.02 * Math.sin((now / 2000 - n) / 2.3);
    const pss = Math.round(mb * MB * wobble(0)), last = now - idle * MIN;
    const self = Math.round(pss * 0.6);
    return {
      key: `${4000 + i}:1`, pid: 4000 + i, startTicks: 1, app, appName, kind: "agent", cmd: app, cwd: `/home/demo/code/${dir}`,
      startedAt: now - (idle + 95) * MIN, pssKb: pss, rssKb: Math.round(pss * 1.15), swapKb: 0, cpuPct: cpu, procCount: 3, threads: 24,
      self: { pssKb: self, anonKb: self, rssKb: self, cpuPct: cpu, swapKb: 0 },
      components: [{ category: "mcp", label: "docs MCP server", pid: 4100 + i, startTicks: 1, procCount: 1, pssKb: pss - self, rssKb: pss - self, cpuPct: 0, hasBrowser: false }],
      hints: [], growthKbPerMin: null, host: null, parentDesc: "zsh",
      history: Array.from({ length: 90 }, (_, n) => ({ t: now - (89 - n) * 2000, mem: mb * MB * wobble(89 - n), cpu: Math.max(0, cpu * wobble(3 * (89 - n))) })),
      rex: { inRex: true, app, appMsg: null, appPid: 4000 + i, appState: state, appUpdatedAt: new Date(last).toISOString(), blockId: `b${i}`, blockLabel: "shell", cwd: `/home/demo/code/${dir}`, sessionId: `s${i}`, sessionLabel: sess, title, windowId: `w${i}`, windowIndex: win, windowLabel: "" },
      plan: state === "working"
        ? { state: "blocked", reason: "It's working", title, sessionId: `x${i}`, lastActiveAt: now, closesAt: null }
        : { state: "waiting", reason: "", title, sessionId: `x${i}`, lastActiveAt: last, closesAt: last + config.idleHours * HOUR },
    };
  });
}

function plans(now) {
  const bar = (label, percent, ms) => ({ id: label, label, percent, resetsAt: new Date(now + ms).toISOString(), severity: "normal" });
  const plan = (app, appName, name, bars) => ({ app, appName, plan: name, detail: null, bars, fetchedAt: now, note: null });
  return [
    plan("claude-code", "Claude Code", "Max", [bar("5-hour session", 38, 2.6 * HOUR), bar("Weekly", 21, 4 * DAY)]),
    plan("grok", "Grok", "Premium", [bar("Weekly limit", 46, 3 * DAY)]),
    plan("antigravity", "Antigravity", "Pro", [bar("Gemini Models weekly", 12, 5 * DAY)]),
    plan("kiro", "Kiro", "Pro", [bar("Monthly Credits", 64, 9 * DAY)]),
  ];
}

const HISTORY = [
  ["claude-code", "Claude Code", "Upgrade the database driver", "shop-api", "Backend", 2, 540, "auto", 1.2],
  ["opencode", "opencode", "Clean up feature flags", "web-app", "Web", 3, 472, "manual", 3.5],
  ["claude-code", "Claude Code", "Draft release notes", "docs-site", "Docs", 1, 388, "auto", 6],
  ["codex", "Codex", "Speed up image loading", "web-app", "Web", 2, 356, "stop", 27],
  ["kiro-cli", "Kiro CLI", "Sketch the audit log", "billing", "Backend", 4, 295, "auto", 31],
  ["claude-code", "Claude Code", "Add retry to webhooks", "shop-api", "Backend", 1, 610, "auto", 52],
];

function hibernate(now) {
  const history = HISTORY.map(([app, appName, title, dir, sess, win, mb, trigger, ago], i) => ({
    id: `h${i}`, app, appName, title, cwd: `/home/demo/code/${dir}`, sessionId: `x${i}`, rexSessionId: `s${i}`, rexSessionLabel: sess, rexWindowIndex: win,
    whereLabel: `${sess} › W${win}`, startedAt: now - (ago + 7) * HOUR, lastActiveAt: now - (ago + 4) * HOUR, hibernatedAt: now - ago * HOUR,
    memKb: mb * MB, procCount: 3, resumeCmd: [app, "--resume", `x${i}`], trigger, status: "hibernated",
  }));
  return { config, history, log: [], dbPath: "" };
}

function tokens(now) {
  const list = agents(now).map((a, i) => {
    const t = AGENTS[i][10];
    return { key: a.key, pid: a.pid, app: a.app, appName: a.appName, title: a.plan.title, cwd: a.cwd, note: null,
      tokens: t && { input: t[0], output: t[1], cacheRead: t[2], cacheWrite: 0, total: t[0] + t[1] + t[2], cost: null, model: AGENTS[i][11] } };
  });
  return { at: now, plans: plans(now), agents: list, notices: [] };
}

function snapshot(now) {
  return {
    at: now, sampleMs: 20, rex: { ok: true, blocks: 9, at: now, server: "local" }, agents: agents(now),
    system: { totalKb: 32 * MB * MB, availKb: 21.4 * MB * MB, swapTotalKb: 0, swapFreeKb: 0, cpus: 12, load1: 1.4 },
    insights: [{ level: "warning", text: "3 agents have been idle for over 30 min and hold 841 MB. Closing them would free that memory." }],
  };
}

const API = { "/api/snapshot": snapshot, "/api/hibernate": hibernate, "/api/tokens": tokens };

createServer(async (req, res) => {
  const path = new URL(req.url, "http://x").pathname;
  const send = (status, type, body) => res.writeHead(status, { "content-type": type }).end(body);
  if (req.method !== "GET") return send(400, "application/json", '{"error":"demo data only"}');
  if (path.startsWith("/api/agent/")) {
    const a = agents(Date.now()).find((x) => x.key === decodeURIComponent(path.slice(11)));
    return a ? send(200, "application/json", JSON.stringify({ ...a, fds: 40, tree: [] })) : send(404, "application/json", '{"error":"not found"}');
  }
  if (API[path]) return send(200, "application/json", JSON.stringify(API[path](Date.now())));
  const name = path === "/" ? "index.html" : basename(path);
  try {
    send(200, TYPES[extname(name)] ?? "application/octet-stream", await readFile(join(PUBLIC, name)));
  } catch {
    send(404, "text/plain", "not found");
  }
}).listen(PORT, "127.0.0.1", () => console.log(`Demo dashboard -> http://127.0.0.1:${PORT}`));
