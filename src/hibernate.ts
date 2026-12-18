// Auto-hibernate: close agents that have been idle for N hours, remember them in a
// history (title + where they were), and bring them back with one click.
import { Database } from "bun:sqlite";
import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import type { Agent } from "./agents";
import * as rex from "./rex";

const DATA = process.env.REX_AGENTS_DATA || join(import.meta.dir, "..", "data");
const CONFIG_FILE = join(DATA, "config.json");
const HISTORY_FILE = join(DATA, "history.json");
mkdirSync(DATA, { recursive: true });

// ------------------------------------------------------------------ persistence

export interface Config {
  enabled: boolean;
  idleHours: number;
  dryRun: boolean; // log what would be closed, close nothing
  closeBlock: boolean; // also close the Rex block once the agent has exited
  keepAlive: string[]; // session IDs the user pinned
}

export interface HistoryEntry {
  id: string;
  app: string;
  appName: string;
  sessionId: string;
  title: string;
  cwd: string;
  rexSessionId: string | null;
  rexSessionLabel: string | null;
  rexWindowIndex: number | null;
  startedAt: number;
  lastActiveAt: number;
  hibernatedAt: number;
  memKb: number;
  procCount: number;
  resumeCmd: string[];
  trigger: "auto" | "manual";
  status: "hibernated" | "resumed";
  resumedAt?: number;
}

export interface LogLine {
  at: number;
  text: string;
}

const DEFAULT_CONFIG: Config = { enabled: true, idleHours: 4, dryRun: false, closeBlock: true, keepAlive: [] };

function readJson<T>(file: string, fallback: T): T {
  try {
    return JSON.parse(readFileSync(file, "utf8"));
  } catch {
    return fallback;
  }
}
function writeJson(file: string, data: unknown) {
  writeFileSync(file + ".tmp", JSON.stringify(data, null, 2));
  renameSync(file + ".tmp", file); // atomic replace
}

export let config: Config = { ...DEFAULT_CONFIG, ...readJson<Partial<Config>>(CONFIG_FILE, {}) };
if (!existsSync(CONFIG_FILE)) writeJson(CONFIG_FILE, config);
export let history: HistoryEntry[] = readJson<HistoryEntry[]>(HISTORY_FILE, []);
export const log: LogLine[] = [];

const say = (text: string) => {
  log.unshift({ at: Date.now(), text });
  log.length = Math.min(log.length, 200);
  console.log(`[hibernate] ${text}`);
};

export function updateConfig(patch: Partial<Config>): Config {
  const next = { ...config };
  if (typeof patch.enabled === "boolean") next.enabled = patch.enabled;
  if (typeof patch.dryRun === "boolean") next.dryRun = patch.dryRun;
  if (typeof patch.closeBlock === "boolean") next.closeBlock = patch.closeBlock;
  if (typeof patch.idleHours === "number" && patch.idleHours >= 0.25 && patch.idleHours <= 168) next.idleHours = patch.idleHours;
  if (Array.isArray(patch.keepAlive)) next.keepAlive = patch.keepAlive.filter((x) => typeof x === "string");
  config = next;
  writeJson(CONFIG_FILE, config);
  return config;
}

const saveHistory = () => writeJson(HISTORY_FILE, history);

// ------------------------------------------------------------------ session resolution

export interface SessionInfo {
  sessionId: string;
  title: string;
  status: "idle" | "busy" | "unknown";
  lastActiveAt: number; // ms epoch of the last state change / activity
  resumeCmd: string[];
}

function claudeSession(a: Agent): SessionInfo | null {
  const d = readJson<any>(join(homedir(), ".claude", "sessions", `${a.pid}.json`), null);
  // procStart guards against a recycled PID pointing at a stale file.
  if (!d?.sessionId || String(d.procStart) !== String(a.startTicks)) return null;
  if (d.kind && d.kind !== "interactive") return null; // SDK / background sessions aren't ours to close
  return {
    sessionId: d.sessionId,
    title: d.name || a.rex?.title || "Claude Code session",
    status: d.status === "idle" ? "idle" : d.status ? "busy" : "unknown",
    lastActiveAt: Number(d.statusUpdatedAt || d.updatedAt || a.startedAt),
    resumeCmd: ["claude", "--resume", d.sessionId],
  };
}

let ocDb: Database | null = null;
function opencodeSession(a: Agent): SessionInfo | null {
  // opencode doesn't record which TUI process shows which session, but Rex's tab title
  // does ("OC | <session title>"). Match that title within the agent's folder.
  const tabTitle = a.rex?.title?.replace(/^OC\s*\|\s*/, "").trim();
  if (!tabTitle || tabTitle === a.rex?.title) return null;
  // Rex shortens long titles with "…", so match those by prefix.
  const truncated = tabTitle.endsWith("…");
  const prefix = tabTitle.replace(/…$/, "");
  try {
    ocDb ??= new Database(join(homedir(), ".local", "share", "opencode", "opencode.db"), { readonly: true });
    type Row = { id: string; title: string; time_updated: number; time_idle: number | null; time_busy: number | null };
    const q = (table: string, extra: string) =>
      ocDb!
        .query(
          `select id, title, time_updated, ${extra} from ${table}
           where directory = ?1 and parent_id is null and time_archived is null
             and (title = ?2 or (?3 and substr(title, 1, length(?4)) = ?4))
           order by time_updated desc limit 2`,
        )
        .all(a.cwd, tabTitle, truncated ? 1 : 0, prefix) as Row[];
    // Newer opencode keeps sessions in session_v2; older versions in session.
    let rows: Row[] = [];
    try {
      rows = q("session_v2", "time_idle, time_busy");
    } catch {}
    if (!rows.length) rows = q("session", "null as time_idle, null as time_busy");
    if (rows.length !== 1) return null; // ambiguous or missing: don't guess
    const r = rows[0];
    const st = a.rex?.appState;
    const rexSince = a.rex?.appUpdatedAt ? Date.parse(a.rex.appUpdatedAt) : 0;
    const dbBusy = r.time_busy != null && (r.time_idle == null || r.time_busy > r.time_idle);
    const rexIdle = st === "idle" || st === "done";
    return {
      sessionId: r.id,
      title: r.title,
      status: dbBusy || (st && !rexIdle) ? "busy" : rexIdle || r.time_idle != null ? "idle" : "unknown",
      lastActiveAt: Math.max(r.time_updated, r.time_idle ?? 0, rexSince),
      resumeCmd: ["opencode", "-s", r.id],
    };
  } catch {
    return null;
  }
}

export function resolveSession(a: Agent): SessionInfo | null {
  if (a.app === "claude-code") return claudeSession(a);
  if (a.app === "opencode") return opencodeSession(a);
  return null;
}

// ------------------------------------------------------------------ eligibility

export interface Plan {
  state: "eligible" | "waiting" | "blocked" | "kept" | "off";
  reason: string;
  closesAt: number | null;
  title: string | null;
  sessionId: string | null;
  lastActiveAt: number | null;
}

export function plan(a: Agent): Plan {
  const s = resolveSession(a);
  const base = { title: s?.title ?? null, sessionId: s?.sessionId ?? null, lastActiveAt: s?.lastActiveAt ?? null, closesAt: null };
  if (!s) return { ...base, state: "blocked", reason: "Can't find a session to resume it from, so it's left alone" };
  if (config.keepAlive.includes(s.sessionId)) return { ...base, state: "kept", reason: "Pinned: never auto-close" };
  if (a.treePids.includes(process.pid)) return { ...base, state: "blocked", reason: "This dashboard is running inside it" };
  if (s.status !== "idle" || a.rex?.appState === "working") return { ...base, state: "blocked", reason: "Working" };
  const job = a.components.find((c) => c.category === "shell" || c.category === "subagent");
  if (job) return { ...base, state: "blocked", reason: `Has a running command: ${job.label.replace(/^Shell: /, "")}` };
  const recentCpu = a.history.slice(-30);
  const avgCpu = recentCpu.reduce((x, p) => x + p.cpu, 0) / Math.max(recentCpu.length, 1);
  if (avgCpu > 15) return { ...base, state: "blocked", reason: `Busy CPU (${Math.round(avgCpu)}%)` };

  const closesAt = s.lastActiveAt + config.idleHours * 3600_000;
  if (!config.enabled) return { ...base, closesAt, state: "off", reason: "Auto-close is off" };
  return Date.now() >= closesAt
    ? { ...base, closesAt, state: "eligible", reason: `Idle for more than ${config.idleHours}h` }
    : { ...base, closesAt, state: "waiting", reason: "Idle" };
}

// ------------------------------------------------------------------ actions

export interface Deps {
  agents: () => Agent[];
  rescan: () => void;
  isAlive: (pid: number, startTicks: number) => boolean;
  startTicks: (pid: number) => number | undefined;
  children: (pid: number) => number[];
  signalTree: (pid: number, sig: "SIGTERM" | "SIGKILL") => unknown;
  signalOne: (pid: number, sig: "SIGKILL") => unknown;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const busy = new Set<string>();

export async function hibernate(a: Agent, trigger: "auto" | "manual", deps: Deps): Promise<HistoryEntry> {
  if (busy.has(a.key)) throw new Error("already closing");
  const s = resolveSession(a);
  if (!s) throw new Error("Can't find this agent's session, so it couldn't be resumed later. Not closing it.");
  busy.add(a.key);
  try {
    // 1. Record first, so the history survives even if closing goes wrong.
    const entry: HistoryEntry = {
      id: `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 7)}`,
      app: a.app,
      appName: a.appName,
      sessionId: s.sessionId,
      title: s.title,
      cwd: a.cwd,
      rexSessionId: a.rex?.sessionId ?? null,
      rexSessionLabel: a.rex?.sessionLabel ?? null,
      rexWindowIndex: a.rex?.windowIndex ?? null,
      startedAt: a.startedAt,
      lastActiveAt: s.lastActiveAt,
      hibernatedAt: Date.now(),
      memKb: a.pssKb,
      procCount: a.procCount,
      resumeCmd: s.resumeCmd,
      trigger,
      status: "hibernated",
    };
    // Re-closing a resumed session replaces its old entry instead of duplicating it.
    history = history.filter((h) => h.sessionId !== s.sessionId);
    history.unshift(entry);
    saveHistory();

    // 2. Stop the agent and everything it started; force-kill stragglers after 5s.
    //    Start times are remembered so a recycled PID is never hit.
    const ticks = new Map(a.treePids.map((p) => [p, deps.startTicks(p)] as const));
    deps.signalTree(a.pid, "SIGTERM");
    for (let i = 0; i < 10 && deps.isAlive(a.pid, a.startTicks); i++) await sleep(500);
    deps.rescan();
    for (const [p, t] of ticks) if (t !== undefined && deps.isAlive(p, t)) deps.signalOne(p, "SIGKILL");

    // 3. Close the Rex block too, but only if nothing else is left running in its shell.
    if (config.closeBlock && a.rex?.shellPid) {
      await sleep(300);
      deps.rescan();
      if (deps.children(a.rex.shellPid).length === 0) {
        // Blocks opened by Resume close on their own when the agent exits, so "not found" is fine.
        await rex.closeBlock(a.rex.sessionId, a.rex.blockId).catch((e) => {
          if (!/not.?found/i.test(e.message)) say(`Couldn't close Rex block: ${e.message}`);
        });
      }
    }
    say(`${trigger === "auto" ? "Auto-closed" : "Closed"} ${a.appName} "${s.title}" (${a.rex ? `${a.rex.sessionLabel} › W${a.rex.windowIndex}` : a.cwd}), freed about ${Math.round(a.pssKb / 1024)} MB`);
    return entry;
  } finally {
    busy.delete(a.key);
  }
}

export async function resume(id: string): Promise<{ entry: HistoryEntry; blockId?: string }> {
  const entry = history.find((h) => h.id === id);
  if (!entry) throw new Error("No such history entry");
  if (!existsSync(entry.cwd)) throw new Error(`The folder ${entry.cwd} no longer exists`);

  // Reopen in the same Rex session if it still exists, otherwise in the default session.
  const sessions: { session_id: string }[] = (await rex.api("session.list").catch(() => ({ sessions: [] }))).sessions;
  const inSession = entry.rexSessionId && sessions.some((x) => x.session_id === entry.rexSessionId) ? entry.rexSessionId : null;
  const out = await rex.run(entry.resumeCmd, { session: inSession, cwd: entry.cwd, label: entry.title.slice(0, 60) });

  entry.status = "resumed";
  entry.resumedAt = Date.now();
  saveHistory();
  say(`Resumed ${entry.appName} "${entry.title}"${inSession ? ` in ${entry.rexSessionLabel}` : ""}`);
  return { entry, blockId: out?.block_ids?.[0] };
}

export function removeEntry(id: string) {
  history = history.filter((h) => h.id !== id);
  saveHistory();
}

// ------------------------------------------------------------------ scheduler

const dryRunNoted = new Set<string>();

export async function tick(deps: Deps) {
  if (!config.enabled) return;
  for (const a of deps.agents()) {
    const p = plan(a);
    if (p.state !== "eligible") continue;
    if (config.dryRun) {
      if (!dryRunNoted.has(a.key)) {
        dryRunNoted.add(a.key);
        say(`[dry run] Would close ${a.appName} "${p.title}" (idle since ${new Date(p.lastActiveAt!).toLocaleString()})`);
      }
      continue;
    }
    try {
      await hibernate(a, "auto", deps);
    } catch (e: any) {
      say(`Couldn't close ${a.appName} pid ${a.pid}: ${e.message}`);
    }
  }
}
