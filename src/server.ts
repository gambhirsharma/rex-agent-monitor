// Rex Agent Monitor - local dashboard for AI agents running on this machine / in Rex.
import { join } from "node:path";
import { scanAll, CpuSampler, systemMem, countFds, type Proc } from "./procs";
import { buildAgents, globalInsights, treeRows, type Agent } from "./agents";
import * as rex from "./rex";
import * as hib from "./hibernate";
import { readFileSync } from "node:fs";

const PORT = Number(process.env.PORT || 7777);
const HOST = process.env.HOST || "127.0.0.1";
const SAMPLE_MS = 2000;
const REX_MS = 4000;
const PUBLIC = join(import.meta.dir, "..", "public");

let procs = new Map<number, Proc>();
let agents: Agent[] = [];
let rexSnap: rex.RexSnapshot = { ok: false, blocks: [], at: 0, error: "loading" };
let lastSampleMs = 0;
const cpu = new CpuSampler();

function sample() {
  const t0 = performance.now();
  const next = scanAll();
  cpu.apply(next);
  procs = next;
  agents = buildAgents(procs, rexSnap.blocks);
  lastSampleMs = lastSampleMs * 0.8 + (performance.now() - t0) * 0.2; // smoothed
}

let rexBusy = false;
async function refreshRex() {
  if (rexBusy) return;
  rexBusy = true;
  try {
    rexSnap = await rex.snapshot();
  } finally {
    rexBusy = false;
  }
}

await refreshRex();
sample();
setInterval(sample, SAMPLE_MS);
setInterval(refreshRex, REX_MS);

// ------------------------------------------------------------------ helpers

const json = (data: unknown, status = 200) =>
  new Response(JSON.stringify(data), { status, headers: { "content-type": "application/json", "cache-control": "no-store" } });

const summary = (a: Agent) => {
  const { treePids, ...rest } = a;
  return { ...rest, history: a.history.slice(-90), plan: hib.plan(a) };
};

/** Find a pid inside a known agent tree. Kills are only allowed for these. */
function locate(pid: number, startTicks: number): { agent: Agent; isRoot: boolean } | null {
  const p = procs.get(pid);
  if (!p || p.startTicks !== startTicks) return null; // gone or pid was reused
  for (const a of agents) if (a.treePids.includes(pid)) return { agent: a, isRoot: a.pid === pid };
  return null;
}

function descendants(pid: number): number[] {
  const kids = new Map<number, number[]>();
  for (const p of procs.values()) (kids.get(p.ppid) ?? kids.set(p.ppid, []).get(p.ppid)!).push(p.pid);
  const out: number[] = [];
  const stack = [pid];
  while (stack.length) {
    const x = stack.pop()!;
    out.push(x);
    stack.push(...(kids.get(x) ?? []));
  }
  return out;
}

function signalTree(pid: number, sig: "SIGTERM" | "SIGKILL") {
  // Signal the whole subtree so MCP servers / browsers don't get orphaned.
  const pids = descendants(pid);
  const results: { pid: number; ok: boolean; error?: string }[] = [];
  for (const x of pids) {
    try {
      process.kill(x, sig);
      results.push({ pid: x, ok: true });
    } catch (e: any) {
      results.push({ pid: x, ok: false, error: e?.code ?? String(e) });
    }
  }
  return results;
}

/** Fresh check straight from /proc (not the 2s-old snapshot): is this exact process still running? */
function isAlive(pid: number, startTicks: number): boolean {
  try {
    const st = readFileSync(`/proc/${pid}/stat`, "utf8");
    const f = st.slice(st.lastIndexOf(")") + 2).split(" ");
    return f[0] !== "Z" && Number(f[19]) === startTicks;
  } catch {
    return false;
  }
}

const hibDeps: hib.Deps = {
  agents: () => agents,
  rescan: sample,
  isAlive,
  startTicks: (pid) => procs.get(pid)?.startTicks,
  children: (pid) => [...procs.values()].filter((p) => p.ppid === pid && p.state !== "Z").map((p) => p.pid),
  signalTree,
  signalOne: (pid, sig) => {
    try {
      process.kill(pid, sig);
    } catch {}
  },
};

// Check for idle agents once a minute (first check 30s after start, once Rex data has settled).
let hibBusy = false;
const hibTick = async () => {
  if (hibBusy) return;
  hibBusy = true;
  try {
    await hib.tick(hibDeps);
  } finally {
    hibBusy = false;
  }
};
setTimeout(() => {
  hibTick();
  setInterval(hibTick, 60_000);
}, 30_000);

// Requests that change anything must carry this header. Browsers can't add custom
// headers cross-origin without a CORS preflight (which we never approve), so other
// sites can't trigger a kill through your browser.
const guard = (req: Request) => req.headers.get("x-rex-agents") === "1";

// ------------------------------------------------------------------ server

Bun.serve({
  hostname: HOST,
  port: PORT,
  async fetch(req) {
    const url = new URL(req.url);
    const path = url.pathname;

    if (req.method === "GET" && path === "/api/snapshot") {
      const sys = systemMem();
      return json({
        at: Date.now(),
        sampleMs: Math.round(lastSampleMs),
        system: sys,
        rex: { ok: rexSnap.ok, error: rexSnap.error, blocks: rexSnap.blocks.length, at: rexSnap.at, server: rex.REX_SERVER || "local" },
        insights: globalInsights(agents, sys),
        agents: agents.map(summary),
      });
    }

    // Compact list for the Rex command palette (see rex/agent-monitor.lua).
    if (req.method === "GET" && path === "/api/brief") {
      return json(
        [...agents]
          .sort((x, y) => y.pssKb - x.pssKb)
          .map((a) => {
            const s = hib.resolveSession(a);
            const p = hib.plan(a);
            const rexIdle = a.rex?.appState === "idle" || a.rex?.appState === "done";
            const idle = s ? s.status === "idle" : rexIdle;
            const since = s?.lastActiveAt ?? (a.rex?.appUpdatedAt ? Date.parse(a.rex.appUpdatedAt) : 0);
            return {
              key: a.key,
              pid: a.pid,
              app: a.appName,
              title: s?.title || a.rex?.title || "",
              cwd: a.cwd.replace(/^\/home\/[^/]+/, "~"),
              memMb: Math.round(a.pssKb / 1024),
              cpu: Math.round(a.cpuPct),
              state: a.rex?.appState === "working" || (s && s.status === "busy") ? "working" : idle ? "idle" : "unknown",
              idleMin: idle && since ? Math.floor((Date.now() - since) / 60_000) : null,
              where: a.rex ? `${a.rex.sessionLabel} › W${a.rex.windowIndex}` : null,
              sessionId: a.rex?.sessionId ?? null,
              blockId: a.rex?.blockId ?? null,
              resumable: !!s,
              plan: { state: p.state, reason: p.reason },
            };
          }),
      );
    }

    if (req.method === "GET" && path === "/api/hibernate") {
      return json({ config: hib.config, history: hib.history, log: hib.log.slice(0, 50) });
    }

    const detail = path.match(/^\/api\/agent\/(\d+):(\d+)$/);
    if (req.method === "GET" && detail) {
      const a = agents.find((x) => x.key === `${detail[1]}:${detail[2]}`);
      if (!a) return json({ error: "agent not found (it may have exited)" }, 404);
      return json({ ...summary(a), history: a.history, fds: countFds(a.pid), tree: treeRows(a, procs) });
    }

    if (req.method === "GET" && path === "/api/capture") {
      const a = agents.find((x) => x.key === url.searchParams.get("key"));
      if (!a?.rex) return json({ error: "agent is not in a Rex block" }, 404);
      try {
        return json({ text: await rex.capture(a.rex.sessionId, a.rex.blockId, 120) });
      } catch (e: any) {
        return json({ error: String(e?.message ?? e) }, 500);
      }
    }

    if (req.method === "POST" && path.startsWith("/api/")) {
      if (!guard(req)) return json({ error: "missing x-rex-agents header" }, 403);
      const body: any = await req.json().catch(() => ({}));

      if (path === "/api/kill") {
        const pid = Number(body.pid), st = Number(body.startTicks);
        const sig = body.signal === "KILL" ? "SIGKILL" : "SIGTERM";
        const loc = locate(pid, st);
        if (!loc) return json({ error: "That process isn't part of a tracked agent, or it has already exited." }, 404);
        const results = signalTree(pid, sig);
        console.log(`[kill] ${sig} ${loc.isRoot ? "agent" : "component"} pid=${pid} (${loc.agent.appName}) -> ${results.length} procs`);
        setTimeout(sample, 600);
        return json({ ok: true, signal: sig, results });
      }

      if (path === "/api/hibernate/config") return json(hib.updateConfig(body));

      if (path === "/api/hibernate/now") {
        const a = agents.find((x) => x.key === body.key);
        if (!a) return json({ error: "agent not found (it may have exited)" }, 404);
        try {
          return json({ ok: true, entry: await hib.hibernate(a, "manual", hibDeps) });
        } catch (e: any) {
          return json({ error: String(e?.message ?? e) }, 400);
        }
      }

      if (path === "/api/hibernate/keep") {
        const id = String(body.sessionId || "");
        if (!id) return json({ error: "sessionId required" }, 400);
        const set = new Set(hib.config.keepAlive);
        body.keep ? set.add(id) : set.delete(id);
        return json(hib.updateConfig({ keepAlive: [...set] }));
      }

      if (path === "/api/hibernate/resume") {
        try {
          const r = await hib.resume(String(body.id));
          setTimeout(() => refreshRex().then(sample), 1500);
          return json({ ok: true, ...r });
        } catch (e: any) {
          return json({ error: String(e?.message ?? e) }, 400);
        }
      }

      if (path === "/api/hibernate/remove") {
        hib.removeEntry(String(body.id));
        return json({ ok: true });
      }

      if (path === "/api/rex/focus" || path === "/api/rex/close") {
        const a = agents.find((x) => x.key === body.key);
        if (!a?.rex) return json({ error: "agent is not in a Rex block" }, 404);
        try {
          if (path.endsWith("focus")) await rex.focusBlock(a.rex.sessionId, a.rex.blockId);
          else {
            await rex.closeBlock(a.rex.sessionId, a.rex.blockId);
            console.log(`[close] rex block ${a.rex.blockId} (${a.appName} pid=${a.pid})`);
            setTimeout(() => refreshRex().then(sample), 500);
          }
          return json({ ok: true });
        } catch (e: any) {
          return json({ error: String(e?.message ?? e) }, 500);
        }
      }
      return json({ error: "not found" }, 404);
    }

    // static files
    const file = Bun.file(join(PUBLIC, path === "/" ? "index.html" : path.replace(/\.\./g, "")));
    if (await file.exists()) return new Response(file);
    return new Response("not found", { status: 404 });
  },
});

console.log(`Rex Agent Monitor -> http://${HOST}:${PORT}  (sampling every ${SAMPLE_MS / 1000}s, rex: ${rexSnap.ok ? `${rexSnap.blocks.length} blocks` : rexSnap.error})`);
console.log(`Auto-close: ${hib.config.enabled ? `on, after ${hib.config.idleHours}h idle${hib.config.dryRun ? " (DRY RUN - nothing will be closed)" : ""}` : "off"}`);
