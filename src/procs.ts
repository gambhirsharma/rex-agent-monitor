// Linux /proc scanner: process table, CPU deltas, and per-process memory detail.
import { readFileSync, readdirSync, readlinkSync } from "node:fs";

export const CLK_TCK = 100; // getconf CLK_TCK on Linux x86_64/arm64
export const PAGE_KB = 4; // 4 KiB pages

export interface Proc {
  pid: number;
  ppid: number;
  comm: string;
  state: string;
  startTicks: number; // starttime in clock ticks since boot (pid-reuse guard)
  cpuTicks: number; // utime + stime
  rssKb: number;
  threads: number;
  uid: number;
  argv: string[];
  exe: string;
  cpuPct: number; // filled by sampler (100 = one full core)
}

export interface MemDetail {
  pssKb: number;
  anonKb: number; // Pss_Anon (heap/stack - the "real" growth signal)
  fileKb: number;
  swapKb: number;
}

const read = (p: string): string | null => {
  try {
    return readFileSync(p, "utf8");
  } catch {
    return null;
  }
};

let bootTimeSec = 0;
export function bootTime(): number {
  if (!bootTimeSec) {
    const m = read("/proc/stat")?.match(/^btime (\d+)/m);
    bootTimeSec = m ? Number(m[1]) : 0;
  }
  return bootTimeSec;
}

export function startedAtMs(p: Proc): number {
  return (bootTime() + p.startTicks / CLK_TCK) * 1000;
}

export const myUid = process.getuid?.() ?? -1;

function readProc(pid: number): Proc | null {
  const stat = read(`/proc/${pid}/stat`);
  if (!stat) return null;
  const open = stat.indexOf("(");
  const close = stat.lastIndexOf(")");
  const comm = stat.slice(open + 1, close);
  const f = stat.slice(close + 2).split(" ");
  // f[0] = field 3 (state); field N is f[N-3]
  const cmd = read(`/proc/${pid}/cmdline`) ?? "";
  const argv = cmd.split("\0").filter(Boolean);
  let exe = "";
  try {
    exe = readlinkSync(`/proc/${pid}/exe`);
  } catch {}
  const uidLine = read(`/proc/${pid}/status`)?.match(/^Uid:\s+(\d+)/m);
  return {
    pid,
    ppid: Number(f[1]),
    comm,
    state: f[0],
    cpuTicks: Number(f[11]) + Number(f[12]),
    threads: Number(f[17]),
    startTicks: Number(f[19]),
    rssKb: Number(f[21]) * PAGE_KB,
    uid: uidLine ? Number(uidLine[1]) : -1,
    argv,
    exe,
    cpuPct: 0,
  };
}

export function scanAll(): Map<number, Proc> {
  const out = new Map<number, Proc>();
  for (const name of readdirSync("/proc")) {
    const c = name.charCodeAt(0);
    if (c < 48 || c > 57) continue;
    const p = readProc(Number(name));
    if (p) out.set(p.pid, p);
  }
  return out;
}

/** CPU% sampler: remembers previous tick counts keyed by pid+start time. */
export class CpuSampler {
  private prev = new Map<string, number>();
  private prevAt = 0;

  apply(procs: Map<number, Proc>) {
    const now = performance.now();
    const dt = (now - this.prevAt) / 1000;
    const next = new Map<string, number>();
    for (const p of procs.values()) {
      const key = `${p.pid}:${p.startTicks}`;
      next.set(key, p.cpuTicks);
      const before = this.prev.get(key);
      if (before !== undefined && dt > 0) {
        p.cpuPct = ((p.cpuTicks - before) / CLK_TCK / dt) * 100;
      }
    }
    this.prev = next;
    this.prevAt = now;
  }
}

/** PSS-based memory (fair share of shared pages; avoids double counting Chrome etc). */
// smaps_rollup is the expensive part of a sample (the kernel walks every mapping),
// so cache it per process for a few seconds. Agent root processes are always fresh.
// TTLs are jittered (5-12s) so refreshes spread across samples instead of spiking together.
const memCache = new Map<string, { exp: number; d: MemDetail }>();
const MEM_TTL_MS = 5000;
export function memDetail(p: Proc, fresh = false): MemDetail {
  const key = `${p.pid}:${p.startTicks}`;
  const hit = memCache.get(key);
  const now = Date.now();
  if (hit && !fresh && now < hit.exp) return hit.d;
  const d = readMemDetail(p);
  memCache.set(key, { exp: now + MEM_TTL_MS + Math.random() * 7000, d });
  if (memCache.size > 3000) for (const [k, v] of memCache) if (now - v.exp > 30_000) memCache.delete(k);
  return d;
}

function readMemDetail(p: Proc): MemDetail {
  const txt = p.uid === myUid ? read(`/proc/${p.pid}/smaps_rollup`) : null;
  if (!txt) return { pssKb: p.rssKb, anonKb: 0, fileKb: 0, swapKb: 0 };
  const get = (k: string) => {
    const m = txt.match(new RegExp(`^${k}:\\s+(\\d+)`, "m"));
    return m ? Number(m[1]) : 0;
  };
  return {
    pssKb: get("Pss"),
    anonKb: get("Pss_Anon"),
    fileKb: get("Pss_File"),
    swapKb: get("SwapPss") || get("Swap"),
  };
}

export function readCwd(pid: number): string {
  try {
    return readlinkSync(`/proc/${pid}/cwd`);
  } catch {
    return "";
  }
}

export function countFds(pid: number): number {
  try {
    return readdirSync(`/proc/${pid}/fd`).length;
  } catch {
    return -1;
  }
}

export interface SystemMem {
  totalKb: number;
  availKb: number;
  swapTotalKb: number;
  swapFreeKb: number;
  cpus: number;
  load1: number;
}

export function systemMem(): SystemMem {
  const mi = read("/proc/meminfo") ?? "";
  const g = (k: string) => Number(mi.match(new RegExp(`^${k}:\\s+(\\d+)`, "m"))?.[1] ?? 0);
  const cpus = (read("/proc/stat") ?? "").match(/^cpu\d+ /gm)?.length ?? 1;
  const load1 = Number((read("/proc/loadavg") ?? "0").split(" ")[0]);
  return {
    totalKb: g("MemTotal"),
    availKb: g("MemAvailable"),
    swapTotalKb: g("SwapTotal"),
    swapFreeKb: g("SwapFree"),
    cpus,
    load1,
  };
}
