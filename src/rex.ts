// Rex integration: talks to the Rex server through the `rex` CLI (`rex api call`).
export const REX_BIN = process.env.REX_BIN || "rex";
export const REX_SERVER = process.env.REX_SERVER || ""; // optional: -S <host label/address>

export interface RexBlock {
  sessionId: string;
  sessionLabel: string;
  windowId: string;
  windowIndex: number; // 1-based position in session
  windowLabel: string;
  blockId: string;
  blockLabel: string;
  title: string;
  shellPid: number | null;
  foregroundPid: number | null;
  foregroundName: string;
  cwd: string;
  // From program_status (agents like Claude Code / opencode report this to Rex)
  app: string | null;
  appState: string | null; // working | idle | done | ...
  appMsg: string | null;
  appUpdatedAt: string | null;
  appPid: number | null;
}

export interface RexSnapshot {
  ok: boolean;
  error?: string;
  blocks: RexBlock[];
  at: number;
}

async function rex(args: string[], timeoutMs = 5000): Promise<string> {
  const full = REX_SERVER ? ["-S", REX_SERVER, ...args] : args;
  const proc = Bun.spawn([REX_BIN, "--autostart=false", ...full], {
    stdout: "pipe",
    stderr: "pipe",
  });
  const timer = setTimeout(() => proc.kill(), timeoutMs);
  const [out, err, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  clearTimeout(timer);
  if (code !== 0) throw new Error(err.trim() || `rex exited ${code}`);
  return out;
}

export async function api(method: string, args?: object, session?: string): Promise<any> {
  const a = ["api", "call"];
  if (session) a.push("-s", session);
  a.push(method);
  if (args) a.push(JSON.stringify(args));
  return JSON.parse(await rex(a));
}

const blockMethod = (sessionId: string, blockId: string, method: string) =>
  api("block.method", { block_id: blockId, method }, sessionId).catch(() => null);

export async function snapshot(): Promise<RexSnapshot> {
  try {
    const { sessions } = await api("session.list");
    const perSession = await Promise.all(
      sessions.map(async (s: any) => {
        const view = await api("session.view", undefined, s.session_id).catch(() => null);
        if (!view) return [];
        const blocks: Promise<RexBlock>[] = [];
        (view.windows ?? []).forEach((w: any, wi: number) => {
          for (const layer of w.layers ?? []) {
            for (const b of layer.blocks ?? []) {
              if (b.creator_name !== "com.superlogical.terminal") continue;
              blocks.push(loadBlock(s, w, wi, b));
            }
          }
        });
        return Promise.all(blocks);
      }),
    );
    return { ok: true, blocks: perSession.flat(), at: Date.now() };
  } catch (e: any) {
    return { ok: false, error: String(e?.message ?? e), blocks: [], at: Date.now() };
  }
}

async function loadBlock(s: any, w: any, wi: number, b: any): Promise<RexBlock> {
  const sid = s.session_id;
  const [proc, status, title] = await Promise.all([
    blockMethod(sid, b.block_id, "process"),
    blockMethod(sid, b.block_id, "program_status"),
    blockMethod(sid, b.block_id, "title"),
  ]);
  // Most recently updated status record wins.
  const rec = (status?.records ?? [])
    .slice()
    .sort((x: any, y: any) => String(y.updated_at).localeCompare(String(x.updated_at)))[0];
  return {
    sessionId: sid,
    sessionLabel: s.label || sid.slice(-6),
    windowId: w.window_id,
    windowIndex: wi + 1,
    windowLabel: w.label ?? "",
    blockId: b.block_id,
    blockLabel: b.label ?? "",
    title: title?.title ?? "",
    shellPid: proc?.child?.pid ?? null,
    foregroundPid: proc?.foreground?.pid ?? null,
    foregroundName: proc?.foreground?.name ?? "",
    cwd: proc?.foreground?.cwd ?? proc?.child?.cwd ?? "",
    app: rec?.effective_app ?? rec?.app ?? null,
    appState: rec?.state ?? null,
    appMsg: rec?.msg ?? null,
    appUpdatedAt: rec?.updated_at ?? null,
    appPid: rec?.owner?.pid ?? null,
  };
}

export async function capture(sessionId: string, blockId: string, lines = 80): Promise<string> {
  const out = await rex(["capture", "-s", sessionId, "-b", blockId, "--trim"], 8000);
  return out.split("\n").slice(-lines).join("\n");
}

export const focusBlock = (sessionId: string, blockId: string) =>
  api("session.focus_block", { block_id: blockId }, sessionId);

export const closeBlock = (sessionId: string, blockId: string) =>
  api("block.close", { block_id: blockId }, sessionId);

/** Start a command in a new Rex window (used to resume a hibernated agent). */
export async function run(cmd: string[], o: { session?: string | null; cwd: string; label?: string }): Promise<any> {
  const a = ["run", "--json", "--interactive", "-c", o.cwd];
  if (o.session) a.push("-s", o.session);
  if (o.label) a.push("--label", o.label);
  const out = await rex([...a, "--", ...cmd], 15000);
  try {
    return JSON.parse(out);
  } catch {
    return null;
  }
}
