// Agent detection, process-tree aggregation and "why is this so big?" analysis.
import { basename } from "node:path";
import { type Proc, type MemDetail, memDetail, startedAtMs, readCwd, myUid } from "./procs";
import type { RexBlock } from "./rex";

// ---------------------------------------------------------------- signatures

interface Sig {
  id: string;
  name: string;
  kind: "agent" | "runtime";
  names?: string[]; // exact basenames (exe / argv0 / script)
  cmd?: RegExp; // substring match on the full command line
  exe?: RegExp;
}

const SIGS: Sig[] = [
  { id: "claude-code", name: "Claude Code", kind: "agent", names: ["claude"], exe: /\/claude\/versions\//, cmd: /@anthropic-ai\/claude-code/ },
  { id: "opencode", name: "opencode", kind: "agent", names: ["opencode"] },
  { id: "codex", name: "Codex", kind: "agent", names: ["codex"], cmd: /@openai\/codex/ },
  { id: "gemini", name: "Gemini CLI", kind: "agent", names: ["gemini"], cmd: /@google\/gemini-cli/ },
  { id: "aider", name: "Aider", kind: "agent", names: ["aider"] },
  { id: "cursor-agent", name: "Cursor Agent", kind: "agent", names: ["cursor-agent"] },
  { id: "goose", name: "Goose", kind: "agent", names: ["goose"] },
  { id: "amp", name: "Amp", kind: "agent", names: ["amp"], cmd: /@sourcegraph\/amp/ },
  { id: "crush", name: "Crush", kind: "agent", names: ["crush"] },
  { id: "qwen", name: "Qwen Code", kind: "agent", names: ["qwen"], cmd: /@qwen-code\// },
  { id: "copilot", name: "Copilot CLI", kind: "agent", names: ["copilot"], cmd: /@github\/copilot/ },
  { id: "kiro", name: "Kiro CLI", kind: "agent", names: ["kiro-cli", "q"] },
  { id: "pi", name: "pi", kind: "agent", cmd: /@mariozechner\/pi-coding-agent/ },
  { id: "ollama", name: "Ollama", kind: "runtime", names: ["ollama"] },
  { id: "llama-server", name: "llama.cpp server", kind: "runtime", names: ["llama-server"] },
  { id: "lmstudio", name: "LM Studio", kind: "runtime", names: ["lms", "lm-studio"] },
];

const APP_NAMES: Record<string, string> = Object.fromEntries(SIGS.map((s) => [s.id, s.name]));
const INTERPRETERS = /^(node|bun|deno|python[\d.]*|uv|ruby)$/;

function matchSig(p: Proc): Sig | null {
  if (p.uid !== myUid) return null;
  const names = new Set<string>();
  if (p.exe) names.add(basename(p.exe).replace(/ \(deleted\)$/, ""));
  if (p.argv[0]) names.add(basename(p.argv[0]));
  // node /path/to/gemini  |  python -m aider  |  bun x.js
  if (p.argv[0] && INTERPRETERS.test(basename(p.exe || p.argv[0]))) {
    const script = p.argv.slice(1).find((a) => !a.startsWith("-"));
    if (script) names.add(basename(script));
    const m = p.argv.indexOf("-m");
    if (m >= 0 && p.argv[m + 1]) names.add(p.argv[m + 1]);
  }
  const cmd = p.argv.join(" ");
  for (const s of SIGS) {
    if (s.names?.some((n) => names.has(n))) return s;
    if (s.exe?.test(p.exe)) return s;
    if (s.cmd?.test(cmd)) return s;
  }
  return null;
}

// ---------------------------------------------------------------- types

export interface ProcRow {
  pid: number;
  ppid: number;
  depth: number;
  name: string;
  cmd: string;
  cpuPct: number;
  rssKb: number;
  pssKb: number;
  anonKb: number;
  swapKb: number;
  threads: number;
}

export interface Component {
  pid: number; // root pid of this subtree (a direct child of the agent)
  startTicks: number;
  label: string;
  category: "mcp" | "browser" | "lsp" | "shell" | "subagent" | "process";
  procCount: number;
  pssKb: number;
  rssKb: number;
  cpuPct: number;
  hasBrowser: boolean;
}

export interface Agent {
  key: string; // pid:startTicks, stable across samples
  pid: number;
  startTicks: number;
  app: string;
  appName: string;
  kind: "agent" | "runtime";
  cmd: string;
  cwd: string;
  startedAt: number;
  // totals (whole tree)
  pssKb: number;
  rssKb: number;
  swapKb: number;
  cpuPct: number;
  procCount: number;
  threads: number;
  // the agent process itself
  self: { pssKb: number; anonKb: number; rssKb: number; cpuPct: number; swapKb: number };
  components: Component[];
  rex: (RexBlock & { inRex: true }) | null;
  parentDesc: string; // for non-Rex agents: what launched it
  hints: Hint[];
  history: { t: number; mem: number; cpu: number }[];
  growthKbPerMin: number | null;
  treePids: number[]; // includes root
}

export interface Hint {
  level: "info" | "warning" | "serious" | "critical";
  text: string;
}

// ---------------------------------------------------------------- build

const HISTORY_MAX = 300; // ~10 min at 2s
const histories = new Map<string, { t: number; mem: number; cpu: number }[]>();

export function buildAgents(procs: Map<number, Proc>, blocks: RexBlock[]): Agent[] {
  const children = new Map<number, number[]>();
  for (const p of procs.values()) {
    if (p.state === "Z") continue; // zombies: already exited, hold no memory, just not reaped yet
    const arr = children.get(p.ppid);
    if (arr) arr.push(p.pid);
    else children.set(p.ppid, [p.pid]);
  }

  // Candidates: signature matches + anything Rex says is an agent (program_status owner).
  const cand = new Map<number, { sig: Sig | null; app: string }>();
  for (const p of procs.values()) {
    const s = matchSig(p);
    if (s) cand.set(p.pid, { sig: s, app: s.id });
  }
  for (const b of blocks) {
    if (b.appPid && b.app && procs.has(b.appPid) && !cand.has(b.appPid)) {
      cand.set(b.appPid, { sig: SIGS.find((s) => s.id === b.app) ?? null, app: b.app });
    }
  }

  // Keep only outermost candidates; nested ones (e.g. `opencode serve` under `opencode`) roll up.
  const isNested = (pid: number) => {
    let cur = procs.get(pid)?.ppid;
    for (let i = 0; cur && cur > 1 && i < 64; i++) {
      if (cand.has(cur)) return true;
      cur = procs.get(cur)?.ppid;
    }
    return false;
  };

  // Rex: map shell pid -> block. Agent belongs to the block whose shell is an ancestor.
  const byShell = new Map<number, RexBlock>();
  for (const b of blocks) if (b.shellPid) byShell.set(b.shellPid, b);
  const findBlock = (pid: number): RexBlock | null => {
    let cur: number | undefined = pid;
    for (let i = 0; cur && cur > 1 && i < 64; i++) {
      const b = byShell.get(cur);
      if (b) return b;
      cur = procs.get(cur)?.ppid;
    }
    return null;
  };

  const agents: Agent[] = [];
  const now = Date.now();
  const seen = new Set<string>();

  for (const [pid, c] of cand) {
    if (isNested(pid)) continue;
    const root = procs.get(pid)!;
    const key = `${pid}:${root.startTicks}`;
    seen.add(key);

    // Walk the tree, collecting per-process detail.
    const mem = new Map<number, MemDetail>();
    const subtree = (start: number): number[] => {
      const out: number[] = [];
      const stack = [start];
      while (stack.length) {
        const x = stack.pop()!;
        out.push(x);
        for (const k of children.get(x) ?? []) stack.push(k);
      }
      return out;
    };
    const treePids = subtree(pid);
    for (const t of treePids) mem.set(t, memDetail(procs.get(t)!, t === pid));

    const sum = (pids: number[], f: (p: Proc, m: MemDetail) => number) =>
      pids.reduce((a, x) => a + f(procs.get(x)!, mem.get(x)!), 0);

    // Component roots: direct children, except nested processes of the same app
    // (e.g. `opencode serve`) are flattened so their MCP servers show up individually.
    const components: Component[] = [];
    const addComponents = (parent: number, depth: number) => {
      for (const cp of children.get(parent) ?? []) {
        const cpProc = procs.get(cp)!;
        if (depth < 4 && cand.get(cp)?.app === c.app) {
          const m = mem.get(cp)!;
          components.push({
            pid: cp, startTicks: cpProc.startTicks, label: `${APP_NAMES[c.app] ?? c.app} helper: ${cpProc.argv.slice(1).join(" ").slice(0, 50) || cpProc.comm}`,
            category: "process", procCount: 1, pssKb: m.pssKb, rssKb: cpProc.rssKb, cpuPct: cpProc.cpuPct, hasBrowser: false,
          });
          addComponents(cp, depth + 1);
          continue;
        }
        const pids = subtree(cp);
        const hasBrowser = pids.some((x) => isBrowser(procs.get(x)!));
        const { label, category } = describeComponent(cpProc, pids.map((x) => procs.get(x)!), cand);
        components.push({
          pid: cp,
          startTicks: cpProc.startTicks,
          label,
          category: hasBrowser && category === "process" ? "browser" : category,
          procCount: pids.length,
          pssKb: sum(pids, (_, m) => m.pssKb),
          rssKb: sum(pids, (p) => p.rssKb),
          cpuPct: sum(pids, (p) => p.cpuPct),
          hasBrowser,
        });
      }
    };
    addComponents(pid, 0);
    components.sort((a, b) => b.pssKb - a.pssKb);

    const selfMem = mem.get(pid)!;
    const block = findBlock(pid);
    const app = block?.app && block.appPid === pid ? block.app : c.app;
    const sig = c.sig ?? SIGS.find((s) => s.id === app) ?? null;

    const pssKb = sum(treePids, (_, m) => m.pssKb);
    const cpuPct = sum(treePids, (p) => p.cpuPct);

    let hist = histories.get(key);
    if (!hist) histories.set(key, (hist = []));
    hist.push({ t: now, mem: pssKb, cpu: cpuPct });
    if (hist.length > HISTORY_MAX) hist.shift();

    const parent = procs.get(root.ppid);
    const agent: Agent = {
      key,
      pid,
      startTicks: root.startTicks,
      app,
      appName: APP_NAMES[app] ?? app,
      kind: sig?.kind ?? "agent",
      cmd: root.argv.join(" ") || root.comm,
      cwd: block?.cwd || readCwd(pid),
      startedAt: startedAtMs(root),
      pssKb,
      rssKb: sum(treePids, (p) => p.rssKb),
      swapKb: sum(treePids, (_, m) => m.swapKb),
      cpuPct,
      procCount: treePids.length,
      threads: sum(treePids, (p) => p.threads),
      self: {
        pssKb: selfMem.pssKb,
        anonKb: selfMem.anonKb,
        rssKb: root.rssKb,
        cpuPct: root.cpuPct,
        swapKb: selfMem.swapKb,
      },
      components,
      rex: block
        ? block.appPid && block.appPid !== pid && !treePids.includes(block.appPid)
          ? { ...block, app: null, appState: null, appMsg: null, appUpdatedAt: null, inRex: true } // status belongs to another program in this block
          : { ...block, inRex: true }
        : null,
      parentDesc: parent ? `${parent.comm} (pid ${parent.pid})` : "",
      hints: [],
      history: hist,
      growthKbPerMin: growth(hist),
      treePids,
    };
    agents.push(agent);
  }

  for (const k of histories.keys()) if (!seen.has(k)) histories.delete(k);

  for (const a of agents) a.hints = analyze(a);
  agents.sort((a, b) => b.pssKb - a.pssKb);
  return agents;
}

export function treeRows(agent: Agent, procs: Map<number, Proc>): ProcRow[] {
  const set = new Set(agent.treePids);
  const kids = new Map<number, number[]>();
  for (const pid of agent.treePids) {
    const p = procs.get(pid);
    if (!p || pid === agent.pid) continue;
    (kids.get(p.ppid) ?? kids.set(p.ppid, []).get(p.ppid)!).push(pid);
  }
  const rows: ProcRow[] = [];
  const visit = (pid: number, depth: number) => {
    const p = procs.get(pid);
    if (!p || !set.has(pid)) return;
    const m = memDetail(p);
    rows.push({
      pid,
      ppid: p.ppid,
      depth,
      name: p.comm,
      cmd: p.argv.join(" ").slice(0, 400) || `[${p.comm}]`,
      cpuPct: p.cpuPct,
      rssKb: p.rssKb,
      pssKb: m.pssKb,
      anonKb: m.anonKb,
      swapKb: m.swapKb,
      threads: p.threads,
    });
    const ks = (kids.get(pid) ?? []).slice();
    ks.sort((a, b) => (procs.get(b)?.rssKb ?? 0) - (procs.get(a)?.rssKb ?? 0));
    for (const k of ks) visit(k, depth + 1);
  };
  visit(agent.pid, 0);
  return rows;
}

// ---------------------------------------------------------------- describe

const isBrowser = (p: Proc) =>
  /^(chrome|chromium|chrome_crashpad|headless_shell|firefox|msedge)/.test(p.comm) ||
  /(chrome-linux|chromium|ms-playwright|puppeteer)/.test(p.exe);

const LSP = /(language-server|langserver|gopls|pyright|rust-analyzer|clangd|tsserver|typescript-language|jdtls|lua-language|vscode-.*-server|biome|eslint_d)/;

function pkgFromRunner(argv: string[]): string | null {
  // npm exec X | npx [-y] X | pnpm dlx X | bunx X | uvx X | uv tool run X | pipx run X | docker run ... image
  const j = argv.join(" ");
  const m =
    j.match(/\b(?:npm exec|npx|pnpm dlx|pnpx|bunx|bun x|uvx|uv tool run|uv run|pipx run|yarn dlx)\s+(?:(?:-y|--yes|-q|--quiet|--from\s+\S+|--package[= ]\S+|--)\s+)*(\S+)/) ??
    j.match(/\bdocker run\b.*?\s([\w./-]+(?::[\w.-]+)?)\s*(?:$|-)/);
  if (!m) return null;
  return m[1].replace(/@(latest|next|[\d^~][\w.-]*)$/, "").replace(/^@[^/]+\/(?=.*mcp)/, "");
}

function describeComponent(
  p: Proc,
  tree: Proc[],
  cand: Map<number, { sig: Sig | null; app: string }>,
): { label: string; category: Component["category"] } {
  const nested = tree.find((t) => cand.has(t.pid));
  if (nested) return { label: `Sub-agent: ${APP_NAMES[cand.get(nested.pid)!.app] ?? nested.comm}`, category: "subagent" };

  const cmd = p.argv.join(" ");
  const pkg = pkgFromRunner(p.argv);
  // Prefer the most descriptive name in the subtree (e.g. "npm exec" -> "crw-mcp").
  const mcpProc = tree.find((t) => /mcp/i.test(t.argv.join(" ")));
  if (pkg || mcpProc || /mcp/i.test(cmd)) {
    let name = pkg ?? "";
    if (!/mcp/i.test(name) && mcpProc) {
      const mcpArg = mcpProc.argv.map((a) => basename(a)).find((a) => /mcp/i.test(a));
      if (mcpArg) name = mcpArg.replace(/\.(js|mjs|cjs|py|ts)$/, "");
    }
    if (name || mcpProc) return { label: `MCP: ${name || mcpProc!.comm}`, category: "mcp" };
  }
  if (LSP.test(cmd)) {
    const n = p.argv.map((a) => basename(a)).find((a) => LSP.test(a)) ?? p.comm;
    return { label: `LSP: ${n}`, category: "lsp" };
  }
  if (/^(bash|zsh|sh|fish|dash)$/.test(p.comm)) {
    const raw = p.argv.slice(1).join(" ").replace(/^-c\s+/, "");
    const ev = raw.match(/\beval '((?:[^']|'\\'')*)'/) ?? raw.match(/\beval "((?:[^"\\]|\\.)*)"/);
    const c = (ev ? ev[1].replace(/'\\''/g, "'") : raw).replace(/\s+/g, " ").trim();
    return { label: `Shell: ${c.slice(0, 70) || p.comm}`, category: "shell" };
  }
  if (isBrowser(p)) return { label: `Browser: ${p.comm}`, category: "browser" };
  const script = INTERPRETERS.test(basename(p.exe || p.argv[0] || ""))
    ? p.argv.slice(1).find((a) => !a.startsWith("-"))
    : null;
  const exeName = p.argv[0] ? basename(p.argv[0]) : p.comm;
  const label = script ? `${p.comm}: ${basename(script)}` : [exeName, ...p.argv.slice(1)].join(" ").slice(0, 70);
  return { label: label || p.comm, category: "process" };
}

// ---------------------------------------------------------------- analysis

function growth(h: { t: number; mem: number }[]): number | null {
  // Least-squares slope over the last ~5 min; null until we have >= 60s of data.
  const cutoff = Date.now() - 5 * 60_000;
  const pts = h.filter((x) => x.t >= cutoff);
  if (pts.length < 8 || pts[pts.length - 1].t - pts[0].t < 60_000) return null;
  const t0 = pts[0].t;
  const n = pts.length;
  let sx = 0, sy = 0, sxx = 0, sxy = 0;
  for (const p of pts) {
    const x = (p.t - t0) / 60_000;
    sx += x; sy += p.mem; sxx += x * x; sxy += x * p.mem;
  }
  const d = n * sxx - sx * sx;
  return d ? (n * sxy - sx * sy) / d : null;
}

export const fmtKb = (kb: number) =>
  kb >= 1024 * 1024 ? `${(kb / 1024 / 1024).toFixed(2)} GB` : kb >= 1024 ? `${Math.round(kb / 1024)} MB` : `${kb} KB`;

const ago = (ms: number) => {
  const s = Math.max(0, (Date.now() - ms) / 1000);
  if (s < 90) return `${Math.round(s)}s`;
  if (s < 5400) return `${Math.round(s / 60)} min`;
  if (s < 172800) return `${(s / 3600).toFixed(1)} h`;
  return `${(s / 86400).toFixed(1)} days`;
};

function analyze(a: Agent): Hint[] {
  const H: Hint[] = [];
  const total = a.pssKb || 1;
  const childKb = total - a.self.pssKb;

  if (childKb / total > 0.5 && a.components.length) {
    H.push({
      level: "info",
      text: `${Math.round((childKb / total) * 100)}% of this agent's memory (${fmtKb(childKb)}) is in ${a.procCount - 1} child processes, not the agent itself.`,
    });
  }

  for (const c of a.components.slice(0, 3)) {
    const share = c.pssKb / total;
    if (share < 0.2 || c.pssKb < 100 * 1024) continue;
    if (c.hasBrowser && c.category !== "mcp") {
      H.push({ level: "warning", text: `${c.label} includes a browser: ${c.procCount} processes, ${fmtKb(c.pssKb)} (${Math.round(share * 100)}%).` });
    } else if (c.hasBrowser) {
      H.push({
        level: "warning",
        text: `${c.label} is running a headless browser: ${c.procCount} processes, ${fmtKb(c.pssKb)} (${Math.round(share * 100)}%). Every agent that loads this MCP server starts its own browser. Disable the server in sessions that don't need it, or kill just this component.`,
      });
    } else if (c.category === "mcp") {
      H.push({ level: "info", text: `${c.label} uses ${fmtKb(c.pssKb)} (${Math.round(share * 100)}%).` });
    } else if (c.category === "lsp") {
      H.push({ level: "info", text: `${c.label} (a language server indexing ${a.cwd || "the project"}) uses ${fmtKb(c.pssKb)}.` });
    } else if (c.category === "shell") {
      H.push({ level: "warning", text: `A tool command is still running and using ${fmtKb(c.pssKb)}: ${c.label.replace(/^Shell: /, "")}` });
    } else if (c.category === "subagent") {
      H.push({ level: "info", text: `${c.label} runs inside this agent and uses ${fmtKb(c.pssKb)}.` });
    } else {
      H.push({ level: "info", text: `Child "${c.label}" uses ${fmtKb(c.pssKb)} (${Math.round(share * 100)}%).` });
    }
  }

  if (a.self.anonKb > 700 * 1024) {
    H.push({
      level: "warning",
      text: `The ${a.appName} process holds ${fmtKb(a.self.anonKb)} of heap. This usually means a long conversation, large tool outputs, or many open files in context. Compacting the conversation or starting a fresh session frees it.`,
    });
  }

  if (a.growthKbPerMin !== null && a.growthKbPerMin > 3 * 1024) {
    H.push({ level: "serious", text: `Memory is growing by about ${fmtKb(a.growthKbPerMin)} per minute over the last few minutes.` });
  }

  if (a.swapKb > 100 * 1024) {
    H.push({ level: "warning", text: `${fmtKb(a.swapKb)} of this agent has been swapped to disk, so the system is short on RAM.` });
  }

  const st = a.rex?.appState;
  if (st && st !== "working" && a.rex?.appUpdatedAt) {
    const since = Date.parse(a.rex.appUpdatedAt);
    if (Date.now() - since > 30 * 60_000 && a.pssKb > 150 * 1024) {
      H.push({
        level: "serious",
        text: `This agent has been ${st} for ${ago(since)} and is still holding ${fmtKb(a.pssKb)}. If you're finished with it, closing it frees that memory.`,
      });
    }
  }

  if (a.cpuPct > 80 && st !== "working") {
    H.push({ level: "serious", text: `Using ${Math.round(a.cpuPct)}% CPU even though Rex reports it as ${st ?? "not working"}. A child process may be stuck.` });
  }

  if (!a.rex && a.kind === "agent") {
    H.push({ level: "info", text: `Not running in a Rex block. It was started by ${a.parentDesc || "an unknown parent"}.` });
  }
  return H;
}

export interface Insight extends Hint {}

export function globalInsights(agents: Agent[], sys: { totalKb: number; availKb: number; swapTotalKb: number; swapFreeKb: number }): Insight[] {
  const out: Insight[] = [];
  const availPct = sys.availKb / sys.totalKb;
  if (availPct < 0.1) {
    out.push({ level: "critical", text: `Memory is very low: only ${fmtKb(sys.availKb)} is available (${Math.round(availPct * 100)}%).` });
  }
  if (sys.swapTotalKb && sys.swapFreeKb / sys.swapTotalKb < 0.1) {
    out.push({ level: "serious", text: `Swap is ${Math.round((1 - sys.swapFreeKb / sys.swapTotalKb) * 100)}% full, so the system will slow down or start killing processes.` });
  }

  const agentTotal = agents.reduce((s, a) => s + a.pssKb, 0);
  if (agentTotal) {
    out.push({
      level: "info",
      text: `${agents.length} agents use ${fmtKb(agentTotal)} together, ${Math.round((agentTotal / sys.totalKb) * 100)}% of RAM.`,
    });
  }

  // Duplicate MCP servers across agents
  const groups = new Map<string, { n: number; kb: number; browser: boolean }>();
  for (const a of agents)
    for (const c of a.components)
      if (c.category === "mcp" || c.category === "lsp") {
        const g = groups.get(c.label) ?? { n: 0, kb: 0, browser: false };
        g.n++; g.kb += c.pssKb; g.browser ||= c.hasBrowser;
        groups.set(c.label, g);
      }
  for (const [label, g] of [...groups].sort((x, y) => y[1].kb - x[1].kb)) {
    if (g.n >= 2 && g.kb > 200 * 1024) {
      out.push({
        level: g.kb > 1024 * 1024 ? "serious" : "warning",
        text: `${label} is running ${g.n} separate copies, one per agent, using ${fmtKb(g.kb)} in total${g.browser ? ", each with its own headless browser" : ""}.`,
      });
    }
  }

  const idle = agents.filter(
    (a) => a.rex?.appState && a.rex.appState !== "working" && a.rex.appUpdatedAt && Date.now() - Date.parse(a.rex.appUpdatedAt) > 30 * 60_000,
  );
  if (idle.length) {
    const kb = idle.reduce((s, a) => s + a.pssKb, 0);
    out.push({ level: "warning", text: `${idle.length} agents have been idle for over 30 min and hold ${fmtKb(kb)}. Closing them would free that memory.` });
  }
  return out;
}
