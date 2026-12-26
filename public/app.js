// Agent Monitor UI - vanilla JS, polls /api/snapshot every 2s.
const $ = (s) => document.querySelector(s);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
const H = { "content-type": "application/json", "x-rex-agents": "1" };

// Fixed app -> categorical slot (color follows the app, never its rank).
const APP_SLOT = { "claude-code": 1, opencode: 2, codex: 3, grok: 4, gemini: 5, aider: 6, "t3-code": 7, "cursor-agent": 8, goose: 6, amp: 8 };
const appColor = (app) => `var(--s${APP_SLOT[app] ?? 8})`;
const SELF_C = "#d7ecff"; // agent process itself (light step)
const KIDS_C = "#3d8adf"; // child processes (dark step)
const LVL_IC = { info: "ℹ", warning: "⚠", serious: "▲", critical: "⛔" };

const S = { snap: null, paused: false, sel: null, detail: null, appFilter: new Set(), peek: null, peekKey: null, hib: null, tokens: null, hibCfgJson: "", tab: "live" };

// ---------------------------------------------------------------- format
const fmtKb = (kb) => (kb >= 1048576 ? `${(kb / 1048576).toFixed(2)} GB` : kb >= 1024 ? `${Math.round(kb / 1024)} MB` : `${Math.round(kb)} KB`);
const fmtTok = (n) => (n >= 1e6 ? `${(n / 1e6).toFixed(n >= 1e7 ? 1 : 2)}M` : n >= 1e3 ? `${(n / 1e3).toFixed(n >= 1e4 ? 0 : 1)}k` : `${Math.round(n || 0)}`);
const fmtPct = (p) => (p >= 10 ? Math.round(p) : p.toFixed(1)) + "%";
const dur = (ms) => {
  const s = Math.max(0, ms / 1000);
  if (s < 60) return `${Math.round(s)}s`;
  if (s < 3600) return `${Math.round(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ${Math.round((s % 3600) / 60)}m`;
  return `${Math.floor(s / 86400)}d ${Math.round((s % 86400) / 3600)}h`;
};
const idleMs = (a) => (a.rex?.appState && a.rex.appState !== "working" && a.rex.appUpdatedAt ? Date.now() - Date.parse(a.rex.appUpdatedAt) : 0);
const narrowScreen = () => window.matchMedia("(max-width: 720px)").matches;
const chartWidth = (el, pad, fallback) => Math.max(240, Math.round((el?.clientWidth || fallback) - pad));
const isService = (a) => a.kind === "service";
const where = (a) => a.host || (a.rex ? `${a.rex.sessionLabel} › W${a.rex.windowIndex}` : isService(a) ? "background service" : "outside Rex");
const shortPath = (p) => (p || "").replace(/^\/home\/[^/]+/, "~");

// ---------------------------------------------------------------- data
async function poll() {
  if (!S.paused) {
    try {
      const r = await fetch("/api/snapshot");
      const [snap, hib, tokens] = await Promise.all([r.json(), fetch("/api/hibernate").then((x) => x.json()), fetch("/api/tokens").then((x) => x.json())]);
      S.snap = snap;
      S.hib = hib;
      S.tokens = tokens;
      render();
      renderHib();
      renderTokens();
      // Deep links: #agent=<pid>:<starttime>, or #block=<rex block id> (from the Rex palette).
      let m = !S.sel && !poll.didHash && location.hash.match(/^#agent=(\d+:\d+)$/);
      const b = !S.sel && !poll.didHash && location.hash.match(/^#block=(.+)$/);
      if (b) {
        const a = S.snap.agents.find((x) => x.rex?.blockId === decodeURIComponent(b[1]));
        if (a) m = [null, a.key];
      }
      poll.didHash = true;
      if (m && S.snap.agents.some((a) => a.key === m[1])) openDrawer(m[1]);
      else if (S.sel) await loadDetail();
    } catch (e) {
      $("#updated").textContent = narrowScreen() ? "Offline" : "Can't reach the monitor server";
    }
  }
  setTimeout(poll, 2000);
}

async function loadDetail() {
  const r = await fetch(`/api/agent/${S.sel}`);
  if (!r.ok) {
    S.detail = null;
    $("#dBody").innerHTML = `<p class="muted">This agent has exited.</p>`;
    return;
  }
  S.detail = await r.json();
  renderDrawer();
}

// ---------------------------------------------------------------- charts
function donut(segs, center, sub) {
  const total = segs.reduce((s, x) => s + x.value, 0) || 1;
  const r = 46, c = 2 * Math.PI * r;
  let offset = 0;
  const rings = segs.map((seg) => {
    const len = (seg.value / total) * c;
    const el = `<circle cx="74" cy="74" r="${r}" fill="none" stroke="${seg.color}" stroke-width="16" stroke-dasharray="${len.toFixed(2)} ${(c - len).toFixed(2)}" stroke-dashoffset="${(-offset).toFixed(2)}" transform="rotate(-90 74 74)"></circle>`;
    offset += len;
    return el;
  }).join("");
  return `<svg viewBox="0 0 148 148" role="img" aria-label="${esc(center)}">
    <circle cx="74" cy="74" r="${r}" fill="none" stroke="var(--surface-3)" stroke-width="16"></circle>
    ${rings}
    <text x="74" y="72" text-anchor="middle" fill="var(--text-primary)" font-size="15" font-weight="650">${esc(center)}</text>
    <text x="74" y="90" text-anchor="middle" fill="var(--text-secondary)" font-size="10">${esc(sub)}</text>
  </svg>`;
}

function ring(percent, tone) {
  const p = Math.min(100, Math.max(0, percent || 0));
  const c = 2 * Math.PI * 42;
  return `<svg class="ring ${tone || ""}" viewBox="0 0 108 108" role="img" aria-label="${Math.round(p)} percent used">
    <circle class="track" cx="54" cy="54" r="42"></circle>
    <circle class="val" cx="54" cy="54" r="42" stroke-dasharray="${c.toFixed(2)}" stroke-dashoffset="${(c * (1 - p / 100)).toFixed(2)}"></circle>
    <text x="54" y="58" text-anchor="middle">${Math.round(p)}%</text>
  </svg>`;
}

function hbars(items, fmt) {
  const max = Math.max(...items.map((x) => x.value), 1);
  if (!items.length) return `<p class="muted">Nothing to chart yet.</p>`;
  return `<div class="hbars">${items.map((it) => `
    <button class="hbar" ${it.key ? `data-key="${esc(it.key)}"` : ""} title="${esc(it.title || it.label)}">
      <span class="hbar-label">${esc(it.label)}</span>
      <span class="hbar-track">${(it.parts || [{ value: it.value, color: it.color }]).map((p) => `<span style="width:${(p.value / max) * 100}%;background:${p.color}"></span>`).join("")}</span>
      <span class="hbar-val">${fmt(it.value)}</span>
    </button>`).join("")}</div>`;
}

function combinedHistory(agents) {
  const series = agents.map((a) => a.history || []).filter((h) => h.length > 1);
  if (!series.length) return [];
  const n = Math.min(...series.map((h) => h.length));
  const out = [];
  for (let i = 0; i < n; i++) {
    const pts = series.map((h) => h[h.length - n + i]);
    out.push({ t: pts[0].t, mem: pts.reduce((s, p) => s + p.mem, 0), cpu: pts.reduce((s, p) => s + (p.cpu || 0), 0) });
  }
  return out;
}

function bindChartHover(root, hist) {
  const ch = root?.querySelector(".chart");
  if (!ch || !hist || hist.length < 2) return;
  const svg = ch.querySelector("svg"), xh = ch.querySelector(".xhair");
  const L = +ch.dataset.l, R = +ch.dataset.r, W = +ch.dataset.w;
  svg.addEventListener("mousemove", (e) => {
    const rect = svg.getBoundingClientRect();
    const vx = ((e.clientX - rect.left) / rect.width) * W;
    const f = Math.min(1, Math.max(0, (vx - L) / (W - L - R)));
    const t = hist[0].t + f * (hist[hist.length - 1].t - hist[0].t);
    let best = hist[0];
    for (const p of hist) if (Math.abs(p.t - t) < Math.abs(best.t - t)) best = p;
    const px = L + ((best.t - hist[0].t) / Math.max(hist[hist.length - 1].t - hist[0].t, 1)) * (W - L - R);
    xh.setAttribute("x1", px); xh.setAttribute("x2", px); xh.setAttribute("visibility", "visible");
    showTip(e, `${new Date(best.t).toLocaleTimeString()}<br><b>${fmtKb(best.mem)}</b> · CPU ${fmtPct(best.cpu)}`);
  });
  svg.addEventListener("mouseleave", () => { xh.setAttribute("visibility", "hidden"); hideTip(); });
}

// ---------------------------------------------------------------- render: top
function render() {
  const d = S.snap;
  const when = new Date(d.at);
  $("#updated").textContent = narrowScreen()
    ? when.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })
    : `Updated ${when.toLocaleTimeString()}`;
  const chip = $("#rexChip");
  chip.textContent = d.rex.ok
    ? (narrowScreen() ? `Rex · ${d.rex.blocks} blocks` : `Rex · ${d.rex.server} · ${d.rex.blocks} blocks`)
    : `Rex unavailable`;
  chip.title = d.rex.error || "";

  const sys = d.system;
  const used = sys.totalKb - sys.availKb;
  const agents = d.agents.filter((a) => !isService(a));
  const tracked = d.agents;
  const agentKb = agents.reduce((s, a) => s + a.pssKb, 0);
  const trackedKb = tracked.reduce((s, a) => s + a.pssKb, 0);
  const agentCpu = agents.reduce((s, a) => s + a.cpuPct, 0);
  const swapUsed = sys.swapTotalKb - sys.swapFreeKb;
  const working = agents.filter((a) => a.rex?.appState === "working").length;
  const idle = agents.filter((a) => a.rex?.appState && a.rex.appState !== "working").length;
  const ramTone = sys.availKb / sys.totalKb < 0.1 ? "critical" : sys.availKb / sys.totalKb < 0.2 ? "warning" : null;
  const otherUsed = Math.max(0, used - trackedKb);
  const ramSegs = [
    { label: "Agents and services", value: trackedKb, color: KIDS_C },
    { label: "Everything else", value: otherUsed, color: "#6d7580" },
    { label: "Free", value: sys.availKb, color: "#2c323a" },
  ];

  renderTokenHome();

  $("#tiles").innerHTML = `
    <div class="tile ram-card">
      ${donut(ramSegs, fmtKb(sys.availKb), "free")}
      <div>
        <div class="label">Machine RAM ${ramTone ? `<span class="flag ${ramTone}">${LVL_IC[ramTone]} low</span>` : ""}</div>
        <div class="value">${fmtKb(used)} <span class="muted" style="font-size:14px">/ ${fmtKb(sys.totalKb)}</span></div>
        <div class="legend">${ramSegs.map((s) => `<span><i style="background:${s.color}"></i>${esc(s.label)} · ${fmtKb(s.value)}</span>`).join("")}</div>
      </div>
    </div>
    <div class="kpis-top">
      <div class="tile">
        <div class="label">Agents running</div>
        <div class="value">${agents.length}</div>
        <div class="sub">${working} working · ${idle} idle · ${agents.length - working - idle} not reporting</div>
      </div>
      <div class="tile">
        <div class="label">Agents' memory</div>
        <div class="value">${fmtKb(agentKb)}</div>
        <div class="sub">${Math.round((agentKb / sys.totalKb) * 100)}% of RAM, fair share</div>
      </div>
      <div class="tile">
        <div class="label">Agents' CPU</div>
        <div class="value">${fmtPct(agentCpu)}</div>
        <div class="sub">of ${sys.cpus * 100}% · ${sys.cpus} cores · load ${sys.load1.toFixed(2)}</div>
      </div>
      <div class="tile">
        <div class="label">Swap ${sys.swapTotalKb && swapUsed / sys.swapTotalKb > 0.9 ? `<span class="flag serious">▲ full</span>` : ""}</div>
        <div class="value">${fmtKb(swapUsed)}</div>
        <div class="meter"><span style="width:${sys.swapTotalKb ? (swapUsed / sys.swapTotalKb) * 100 : 0}%;background:#8b939e"></span></div>
        <div class="sub">of ${fmtKb(sys.swapTotalKb)}</div>
      </div>
    </div>`;

  $("#insights").innerHTML = d.insights
    .map((i) => `<div class="insight lvl-${i.level}"><span class="ic" aria-label="${i.level}">${LVL_IC[i.level]}</span><span>${esc(i.text)}</span></div>`)
    .join("");

  const hist = combinedHistory(tracked);
  const chartW = chartWidth($("#liveCharts"), narrowScreen() ? 26 : 34, 960);
  $("#liveCharts").innerHTML = `
    <div class="chart-card chart-wide">
      <div class="head"><h2>Tracked memory, last few minutes</h2><span class="muted">${hist.length ? `${fmtKb(hist[hist.length - 1].mem)} now` : "collecting"}</span></div>
      ${memChart(hist, "liveMemChart", chartW)}
    </div>`;
  bindChartHover($("#liveCharts"), hist);

  const apps = [...new Set(d.agents.map((a) => a.app))];
  $("#appFilters").innerHTML = apps
    .map((app) => {
      const a = d.agents.find((x) => x.app === app);
      const n = d.agents.filter((x) => x.app === app).length;
      return `<button data-app="${esc(app)}" class="${S.appFilter.has(app) ? "on" : ""}"><span class="dot" style="background:${appColor(app)}"></span>${esc(a.appName)} · ${n}</button>`;
    })
    .join("");

  renderRows();
}

function filtered() {
  const q = $("#search").value.trim().toLowerCase();
  let list = S.snap.agents.filter((a) => {
    if (S.appFilter.size && !S.appFilter.has(a.app)) return false;
    if ($("#idleOnly").checked && idleMs(a) < 30 * 60_000) return false;
    if (!q) return true;
    const hay = [a.appName, a.host, a.cwd, a.cmd, a.pid, a.rex?.sessionLabel, a.rex?.title, a.rex?.appMsg, ...a.components.map((c) => c.label)].join(" ").toLowerCase();
    return hay.includes(q);
  });
  const by = $("#sortBy").value;
  const f = {
    mem: (a, b) => b.pssKb - a.pssKb,
    cpu: (a, b) => b.cpuPct - a.cpuPct,
    idle: (a, b) => idleMs(b) - idleMs(a),
    age: (a, b) => a.startedAt - b.startedAt,
    loc: (a, b) => where(a).localeCompare(where(b)),
  }[by];
  return list.sort(f);
}

function sparkline(hist, w = 110, h = 26) {
  if (!hist || hist.length < 2) return `<svg width="${w}" height="${h}"></svg>`;
  const vals = hist.map((p) => p.mem);
  const min = Math.min(...vals), max = Math.max(...vals);
  const span = Math.max(max - min, max * 0.15, 10240); // don't amplify a few MB of noise into a cliff
  const pts = vals.map((v, i) => `${((i / (vals.length - 1)) * (w - 4) + 2).toFixed(1)},${(h - 3 - ((v - min) / span) * (h - 6)).toFixed(1)}`);
  const last = pts[pts.length - 1].split(",");
  return `<svg width="${w}" height="${h}" class="spark"><polyline points="${pts.join(" ")}" fill="none" stroke="${KIDS_C}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/><circle cx="${last[0]}" cy="${last[1]}" r="2.5" fill="${KIDS_C}"/></svg>`;
}

function stateBadge(a) {
  if (isService(a)) return `<span class="badge"><span class="ic">◌</span>service</span>`;
  const st = a.rex?.appState;
  if (!st) return `<span class="badge"><span class="ic">◌</span>${a.rex ? "no status" : "unknown"}</span>`;
  const idle = idleMs(a);
  const label = st === "working" ? "working" : `${st}${idle ? ` · ${dur(idle)}` : ""}`;
  return `<span class="badge ${st === "working" ? "working" : ""}" title="${esc(a.rex.appMsg || "")}"><span class="ic">${st === "working" ? "●" : "○"}</span>${esc(label)}</span>`;
}

function planLine(a) {
  const p = a.plan;
  if (!p || isService(a)) return "";
  const dry = S.hib?.config.dryRun ? " (dry run)" : "";
  if (p.state === "waiting") {
    const left = p.closesAt - Date.now();
    return `<div class="plan ${left < 3600_000 ? "soon" : ""}" title="Auto-closes after ${S.hib?.config.idleHours}h idle">☾ auto-close in ${dur(left)}${dry}</div>`;
  }
  if (p.state === "eligible") return `<div class="plan soon">☾ closing at next check${dry}</div>`;
  if (p.state === "kept") return `<div class="plan" title="${esc(p.reason)}">📌 kept alive</div>`;
  if (p.state === "blocked" && p.reason !== "Working") return `<div class="plan" title="${esc(p.reason)}">won't auto-close: ${esc(p.reason)}</div>`;
  return "";
}

function renderRows() {
  const list = filtered();
  const maxKb = Math.max(...S.snap.agents.map((a) => a.pssKb), 1);
  $("#empty").hidden = list.length > 0;
  $("#rows").innerHTML = list
    .map((a) => {
      const kidsKb = Math.max(0, a.pssKb - a.self.pssKb);
      const worst = a.hints.find((h) => h.level === "critical") || a.hints.find((h) => h.level === "serious") || a.hints.find((h) => h.level === "warning");
      const sub = a.rex?.appMsg || a.rex?.title?.replace(/^[^\w~/]+\s*/, "") || shortPath(a.cwd);
      return `<article class="agent-card ${S.sel === a.key ? "sel" : ""}" data-key="${a.key}">
        <div class="row">
          <div class="agent-id">
            <div class="agent-name"><span class="dot" style="background:${appColor(a.app)}"></span>${esc(a.appName)}
              <span class="muted" style="font-weight:400;font-size:12px">pid ${a.pid}</span>
              ${worst ? `<span class="flags"><span class="flag ${worst.level}" title="${esc(worst.text)}">${LVL_IC[worst.level]}</span></span>` : ""}
            </div>
            <div class="agent-sub" title="${esc(sub)}">${esc(sub)}</div>
          </div>
          <div class="where">${esc(where(a))}<div class="muted" title="${esc(a.cwd)}">${esc(shortPath(a.cwd).split("/").slice(-2).join("/"))}</div>${stateBadge(a)}${planLine(a)}</div>
          <div class="memcell">
            <div class="v">${fmtKb(a.pssKb)} <span class="muted" style="font-weight:400">· CPU ${fmtPct(a.cpuPct)} · ${a.procCount} procs · ${dur(Date.now() - a.startedAt)}</span></div>
            <div class="bar" title="Agent process ${fmtKb(a.self.pssKb)} · child processes ${fmtKb(kidsKb)}">
              <span style="width:${(a.self.pssKb / maxKb) * 100}%;background:${SELF_C}"></span>
              <span style="width:${(kidsKb / maxKb) * 100}%;background:${appColor(a.app)}"></span>
            </div>
          </div>
          <div class="sparkcell" data-key="${a.key}">${sparkline(a.history)}</div>
          <div class="actions">
            <button class="btn small" data-act="analyze">Analyze</button>
            ${a.rex ? `<button class="btn small ghost" data-act="jump" title="Focus this block in Rex">Jump</button>` : ""}
            <button class="btn small danger" data-act="kill" title="Stop this agent and all its child processes">Stop</button>
          </div>
        </div>
      </article>`;
    })
    .join("");
}

// ---------------------------------------------------------------- drawer
function openDrawer(key) {
  S.sel = key;
  S.peek = S.peekKey === key ? S.peek : null;
  $("#drawer").hidden = false;
  history.replaceState(null, "", `#agent=${key}`);
  $("#dBody").innerHTML = `<p class="muted">Loading…</p>`;
  renderRows();
  loadDetail();
}
function closeDrawer() {
  S.sel = null;
  S.detail = null;
  $("#drawer").hidden = true;
  history.replaceState(null, "", location.pathname);
  renderRows();
}

function breakdown(a) {
  // Agent process + top components; the rest folds into "Other". Colors are assigned
  // by component pid order (stable while components live), not by size rank.
  const top = a.components.filter((c) => c.pssKb > 0).slice(0, 6);
  const rest = a.components.slice(6).reduce((s, c) => s + c.pssKb, 0) + a.components.slice(0, 6).filter((c) => c.pssKb <= 0).reduce((s, c) => s + c.pssKb, 0);
  // The agent itself wears its app color; components take the remaining slots in order.
  const selfSlot = APP_SLOT[a.app] ?? 8;
  const slots = [1, 2, 3, 4, 5, 6, 7, 8].filter((n) => n !== selfSlot);
  const byPid = [...top].sort((x, y) => x.pid - y.pid);
  const color = new Map(byPid.map((c, i) => [c.pid, `var(--s${slots[i]})`]));
  const segs = [{ label: `${a.appName} process`, kb: a.self.pssKb, color: appColor(a.app) }, ...top.map((c) => ({ label: c.label, kb: c.pssKb, color: color.get(c.pid), pid: c.pid }))];
  if (rest > 0) segs.push({ label: "Other children", kb: rest, color: "var(--other)" });
  return { segs, color };
}

function memChart(hist, id = "memChart", width = 900) {
  // Use the real pixel width so the SVG viewBox matches the rendered box and
  // axis text is never stretched horizontally.
  const W = Math.max(240, Math.round(width)), Hh = 190, L = W < 420 ? 50 : 58, R = 14, T = 12, B = 26;
  if (!hist || hist.length < 2) return `<p class="muted">Collecting samples…</p>`;
  const vals = hist.map((p) => p.mem);
  const max = Math.max(...vals) * 1.1, min = 0;
  const t0 = hist[0].t, t1 = hist[hist.length - 1].t;
  const x = (t) => L + ((t - t0) / Math.max(t1 - t0, 1)) * (W - L - R);
  const y = (v) => T + (1 - (v - min) / (max - min || 1)) * (Hh - T - B);
  const ticks = [0, max / 2, max].map((v) => `<line x1="${L}" x2="${W - R}" y1="${y(v)}" y2="${y(v)}" stroke="var(--grid)" stroke-width="1"/><text x="${L - 6}" y="${y(v) + 4}" text-anchor="end">${fmtKb(v)}</text>`).join("");
  const path = hist.map((p, i) => `${i ? "L" : "M"}${x(p.t).toFixed(1)},${y(p.mem).toFixed(1)}`).join("");
  const area = `${path}L${x(t1)},${y(0)}L${x(t0)},${y(0)}Z`;
  return `<div class="chart" id="${id}" data-l="${L}" data-r="${R}" data-w="${W}">
    <svg viewBox="0 0 ${W} ${Hh}" role="img" aria-label="Tracked memory over time">
      <g class="axis">${ticks}
        <text x="${L}" y="${Hh - 4}">${dur(t1 - t0)} ago</text><text x="${W - R}" y="${Hh - 4}" text-anchor="end">now</text></g>
      <path d="${area}" fill="${KIDS_C}" fill-opacity="0.16"/>
      <path d="${path}" fill="none" stroke="${KIDS_C}" stroke-width="2" vector-effect="non-scaling-stroke"/>
      <line class="xhair" y1="${T}" y2="${Hh - B}" stroke="var(--axis)" stroke-width="1" vector-effect="non-scaling-stroke" visibility="hidden"/>
    </svg></div>`;
}

function renderDrawer() {
  const a = S.detail;
  if (!a) return;
  const { segs, color } = breakdown(a);
  const total = segs.reduce((s, x) => s + x.kb, 0) || 1;
  const g = a.growthKbPerMin;

  $("#dTitle").innerHTML = `<h2><span class="dot" style="background:${appColor(a.app)}"></span>${esc(a.appName)} <span class="muted" style="font-size:13px;font-weight:400">pid ${a.pid}</span></h2>
    <div class="muted">${esc(where(a))}${a.rex?.title ? ` · ${esc(a.rex.title)}` : ""}</div>`;

  const scrollTop = $("#dBody").scrollTop;
  $("#dBody").innerHTML = `
    <div class="kpis">
      <div class="kpi"><div class="label">Memory (whole tree)</div><div class="value">${fmtKb(a.pssKb)}</div></div>
      <div class="kpi"><div class="label">Agent process heap</div><div class="value">${fmtKb(a.self.anonKb)}</div></div>
      <div class="kpi"><div class="label">CPU</div><div class="value">${fmtPct(a.cpuPct)}</div></div>
      <div class="kpi"><div class="label">Trend</div><div class="value">${g === null ? "…" : `${g >= 0 ? "+" : "−"}${fmtKb(Math.abs(g))}/min`}</div></div>
    </div>
    <div class="action-row">
      ${a.rex ? `<button class="btn" data-dact="jump">Jump to block in Rex</button><button class="btn" data-dact="peek">${S.peek ? "Refresh terminal" : "Show terminal"}</button>` : ""}
      ${a.plan?.sessionId ? `<button class="btn primary" data-dact="hibernate" title="Save to History and close. You can reopen it later from the History tab.">Hibernate now</button>
      <button class="btn" data-dact="keep">${a.plan.state === "kept" ? "Allow auto-close" : "📌 Keep alive"}</button>` : ""}
      <button class="btn danger" data-dact="term">Stop agent (SIGTERM)</button>
      <button class="btn danger" data-dact="kill">Force kill (SIGKILL)</button>
      ${a.rex ? `<button class="btn danger" data-dact="close">Close Rex block</button>` : ""}
    </div>

    <h3>Why it's using memory</h3>
    ${a.hints.length ? a.hints.map((h) => `<div class="insight lvl-${h.level}" style="margin-bottom:6px"><span class="ic">${LVL_IC[h.level]}</span><span>${esc(h.text)}</span></div>`).join("") : `<p class="muted">Nothing unusual found.</p>`}

    <h3>Memory breakdown</h3>
    <div class="stack" id="stack">${segs.map((s, i) => `<span data-i="${i}" style="width:${(s.kb / total) * 100}%;background:${s.color}"></span>`).join("")}</div>
    <div class="legend">${segs.map((s) => `<span><i style="background:${s.color}"></i>${esc(s.label)} · ${fmtKb(s.kb)}</span>`).join("")}</div>
    <div class="table-wrap"><table class="comp">
      <thead><tr><th>Component</th><th class="num">Memory</th><th class="num">CPU</th><th class="num">Procs</th><th></th></tr></thead>
      <tbody>
        <tr><td><span class="dot" style="background:${appColor(a.app)}"></span> ${esc(a.appName)} process itself <span class="cat">agent</span></td><td class="num">${fmtKb(a.self.pssKb)}</td><td class="num">${fmtPct(a.self.cpuPct)}</td><td class="num">1</td><td></td></tr>
        ${a.components
          .map(
            (c) => `<tr><td><span class="dot" style="background:${color.get(c.pid) ?? "var(--other)"}"></span> ${esc(c.label)} <span class="cat">${c.category}${c.hasBrowser ? " · browser" : ""}</span></td>
          <td class="num">${fmtKb(c.pssKb)}</td><td class="num">${fmtPct(c.cpuPct)}</td><td class="num">${c.procCount}</td>
          <td class="num"><button class="btn small danger" data-kill-comp="${c.pid}:${c.startTicks}" data-label="${esc(c.label)}" data-n="${c.procCount}" data-kb="${c.pssKb}">Kill</button></td></tr>`,
          )
          .join("")}
      </tbody>
    </table></div>

    <h3>Memory over time</h3>
    ${memChart(a.history, "memChart", chartWidth($("#dBody"), narrowScreen() ? 30 : 38, 720))}

    ${S.peek && S.peekKey === a.key ? `<h3>Terminal (last lines)</h3><pre class="peek">${esc(S.peek)}</pre>` : ""}

    <h3>Details</h3>
    <div class="kv">
      <div>Folder</div><div class="mono">${esc(a.cwd)}</div>
      <div>Command</div><div class="mono">${esc(a.cmd)}</div>
      <div>Started</div><div>${new Date(a.startedAt).toLocaleString()} (${dur(Date.now() - a.startedAt)} ago)</div>
      <div>Status</div><div>${esc(a.rex?.appState ?? "—")}${a.rex?.appMsg ? ` · ${esc(a.rex.appMsg)}` : ""}</div>
      <div>Session</div><div>${a.plan?.sessionId ? `${esc(a.plan.title)} <span class="muted mono">${esc(a.plan.sessionId)}</span>` : `<span class="muted">${esc(a.plan?.reason ?? "unknown")}</span>`}</div>
      <div>Auto-close</div><div>${a.plan?.state === "waiting" ? `in ${dur(a.plan.closesAt - Date.now())}` : esc(a.plan?.reason ?? "—")}</div>
      <div>RSS / swap</div><div>${fmtKb(a.rssKb)} RSS (counts shared pages more than once) · ${fmtKb(a.swapKb)} swapped</div>
      <div>Threads</div><div>${a.threads} threads · ${a.fds >= 0 ? `${a.fds} open files` : ""}</div>
      ${a.rex ? `<div>Rex block</div><div class="mono">${esc(a.rex.blockId)}</div>` : `<div>Parent</div><div>${esc(a.parentDesc)}</div>`}
    </div>

    <h3>Process tree (${a.tree.length})</h3>
    <div class="table-wrap"><table class="tree">
      <thead><tr><th>Process</th><th class="num">PSS</th><th class="num">Heap</th><th class="num">CPU</th><th class="num">PID</th></tr></thead>
      <tbody>${a.tree
        .map(
          (r) => `<tr title="${esc(r.cmd)}"><td class="cmd" style="padding-left:${8 + r.depth * 14}px">${r.depth ? "└ " : ""}<b>${esc(r.name)}</b> <span class="muted">${esc(r.cmd.slice(0, 140))}</span></td>
          <td class="num" data-label="PSS">${fmtKb(r.pssKb)}</td><td class="num" data-label="Heap">${fmtKb(r.anonKb)}</td><td class="num" data-label="CPU">${fmtPct(r.cpuPct)}</td><td class="num muted" data-label="PID">${r.pid}</td></tr>`,
        )
        .join("")}</tbody>
    </table></div>`;
  $("#dBody").scrollTop = scrollTop;

  // hover: stacked bar
  $("#stack").addEventListener("mousemove", (e) => {
    const i = e.target.dataset?.i;
    if (i === undefined) return hideTip();
    const s = segs[i];
    showTip(e, `<b>${esc(s.label)}</b><br>${fmtKb(s.kb)} · ${Math.round((s.kb / total) * 100)}%`);
  });
  $("#stack").addEventListener("mouseleave", hideTip);

  bindChartHover($("#dBody"), a.history);
}

// ---------------------------------------------------------------- actions
function confirmBox(title, html, okLabel = "Confirm") {
  return new Promise((resolve) => {
    $("#mTitle").textContent = title;
    $("#mText").innerHTML = html;
    $("#mOk").textContent = okLabel;
    $("#modal").hidden = false;
    const done = (v) => { $("#modal").hidden = true; $("#mOk").onclick = $("#mCancel").onclick = null; resolve(v); };
    $("#mOk").onclick = () => done(true);
    $("#mCancel").onclick = () => done(false);
  });
}

function toast(msg) {
  const t = $("#toast");
  t.textContent = msg;
  t.hidden = false;
  clearTimeout(toast.t);
  toast.t = setTimeout(() => (t.hidden = true), 3500);
}

async function post(path, body) {
  const r = await fetch(path, { method: "POST", headers: H, body: JSON.stringify(body) });
  const j = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(j.error || r.statusText);
  return j;
}

const agentByKey = (k) => S.snap?.agents.find((a) => a.key === k) || (S.detail?.key === k ? S.detail : null);

async function stopAgent(a, signal = "TERM") {
  const ok = await confirmBox(
    signal === "KILL" ? "Force kill agent?" : "Stop agent?",
    `<p><b>${esc(a.appName)}</b> (pid ${a.pid}) in ${esc(where(a))}<br><span class="muted">${esc(shortPath(a.cwd))}</span></p>
     <p>This sends ${signal === "KILL" ? "<b>SIGKILL</b>, which ends it immediately with no chance to save," : "<b>SIGTERM</b>, which asks it to exit,"} to the agent and all <b>${a.procCount - 1}</b> of its child processes (MCP servers, browsers, running tools). That frees about <b>${fmtKb(a.pssKb)}</b>.</p>
     ${a.rex?.appState === "working" ? `<p class="flag critical">⛔ This agent is working right now.</p>` : ""}
     ${isService(a) ? `<p class="flag serious">▲ This also stops every agent ${esc(a.appName)} is running. If it runs as a systemd service, it may start again by itself.</p>` : ""}
     ${a.rex ? `<p class="muted">The Rex block stays open and returns to its shell.</p>` : ""}`,
    signal === "KILL" ? "Force kill" : "Stop agent",
  );
  if (!ok) return;
  try {
    const r = await post("/api/kill", { pid: a.pid, startTicks: a.startTicks, signal });
    toast(`Sent ${r.signal} to ${r.results.filter((x) => x.ok).length} processes`);
  } catch (e) { toast(`Failed: ${e.message}`); }
}

async function killComponent(pid, startTicks, label, n, kb) {
  const ok = await confirmBox(
    "Kill component?",
    `<p><b>${esc(label)}</b> (pid ${pid}, ${n} processes, ${fmtKb(kb)})</p>
     <p>Sends SIGTERM to this process and its children. The agent keeps running, but tools from this component stop working until the agent restarts it. For MCP servers, Claude Code's <code>/mcp</code> command can reconnect it.</p>`,
    "Kill component",
  );
  if (!ok) return;
  try {
    const r = await post("/api/kill", { pid, startTicks, signal: "TERM" });
    toast(`Sent ${r.signal} to ${r.results.filter((x) => x.ok).length} processes`);
  } catch (e) { toast(`Failed: ${e.message}`); }
}

async function closeBlock(a) {
  const ok = await confirmBox(
    "Close Rex block?",
    `<p>This closes the Rex terminal block <b>${esc(where(a))}</b> (${esc(a.rex.title || a.rex.blockLabel)}), and with it the shell and everything running in it, including <b>${esc(a.appName)}</b>.</p>`,
    "Close block",
  );
  if (!ok) return;
  try { await post("/api/rex/close", { key: a.key }); toast("Block closed"); closeDrawer(); } catch (e) { toast(`Failed: ${e.message}`); }
}

async function jump(a) {
  try { await post("/api/rex/focus", { key: a.key }); toast(`Focused ${where(a)} in Rex`); } catch (e) { toast(`Failed: ${e.message}`); }
}

async function peek(a) {
  const r = await fetch(`/api/capture?key=${encodeURIComponent(a.key)}`);
  const j = await r.json();
  S.peek = j.text ?? `Error: ${j.error}`;
  S.peekKey = a.key;
  renderDrawer();
}

// ---------------------------------------------------------------- hibernate / history
async function hibernateNow(a) {
  const ok = await confirmBox(
    "Hibernate this agent?",
    `<p><b>${esc(a.plan.title)}</b><br><span class="muted">${esc(a.appName)} · ${esc(where(a))} · ${esc(shortPath(a.cwd))}</span></p>
     <p>It's saved to <b>History</b> and then closed with all its child processes, freeing about <b>${fmtKb(a.pssKb)}</b>. Click <b>Resume</b> in History to reopen the same conversation in a new Rex window.</p>
     ${a.rex?.appState === "working" ? `<p class="flag critical">⛔ This agent is working right now.</p>` : ""}`,
    "Hibernate",
  );
  if (!ok) return;
  try {
    await post("/api/hibernate/now", { key: a.key });
    toast("Hibernated. It's in History now.");
    closeDrawer();
  } catch (e) { toast(`Failed: ${e.message}`); }
}

async function keepAlive(a, keep) {
  try {
    await post("/api/hibernate/keep", { sessionId: a.plan.sessionId, keep });
    toast(keep ? "Pinned. This agent won't be auto-closed." : "It can be auto-closed again.");
    loadDetail();
  } catch (e) { toast(`Failed: ${e.message}`); }
}

async function setCfg(patch) {
  try {
    S.hib.config = await post("/api/hibernate/config", patch);
    S.hibCfgJson = "";
    renderHib();
  } catch (e) { toast(`Failed: ${e.message}`); }
}

function renderHib() {
  const h = S.hib;
  if (!h) return;
  const c = h.config;
  const agents = S.snap?.agents ?? [];
  const waiting = agents.filter((a) => a.plan?.state === "waiting").sort((x, y) => x.plan.closesAt - y.plan.closesAt);
  const due = agents.filter((a) => a.plan?.state === "eligible");
  const live = h.history.filter((e) => e.status === "hibernated").length;
  $("#liveCount").textContent = agents.filter((a) => !isService(a)).length;
  $("#histCount").textContent = live || "";

  // Don't clobber the hours input while someone is typing in it.
  const cfgJson = JSON.stringify(c) + due.length + (waiting[0]?.key ?? "") + Math.floor(Date.now() / 60000);
  if (cfgJson !== S.hibCfgJson && !$("#hibBar").contains(document.activeElement)) {
    S.hibCfgJson = cfgJson;
    const next = due.length
      ? `${due.length} agent${due.length > 1 ? "s" : ""} ${c.dryRun ? "would be closed (dry run)" : "closing at the next check"}`
      : waiting.length
        ? `Next: “${esc(waiting[0].plan.title)}” in ${dur(waiting[0].plan.closesAt - Date.now())}`
        : "No agents waiting to close";
    $("#hibBar").innerHTML = `
      <span class="title">☾ Auto-close idle agents</span>
      <label class="switch hib-on"><input type="checkbox" id="cfgEnabled" ${c.enabled ? "checked" : ""}/> On</label>
      <label class="switch">after <input type="number" id="cfgHours" min="0.25" max="168" step="0.5" value="${c.idleHours}"/> hours idle</label>
      <label class="switch" title="Log what would be closed, but close nothing"><input type="checkbox" id="cfgDry" ${c.dryRun ? "checked" : ""}/> Dry run</label>
      <label class="switch" title="Also close the Rex block once the agent exits (only if nothing else runs in it)"><input type="checkbox" id="cfgBlock" ${c.closeBlock ? "checked" : ""}/> Close Rex block too</label>
      ${c.enabled && c.dryRun ? `<span class="dry">dry run: nothing is closed</span>` : ""}
      <span class="next">${c.enabled ? next : "Off"}</span>`;
  }
  if (S.tab === "history") renderHistory();
}

function renderHistory() {
  const h = S.hib;
  const closed = h.history || [];
  const freed = closed.reduce((s, e) => s + (e.memKb || 0), 0);
  const byApp = {};
  for (const e of closed) byApp[e.appName] = (byApp[e.appName] || 0) + (e.memKb || 0);
  const recent = [...closed].sort((a, b) => b.hibernatedAt - a.hibernatedAt).slice(0, 8);
  $("#historyCharts").innerHTML = `
    <div class="chart-card">
      <div class="head"><h2>Memory freed by recent closes</h2><span class="muted">${fmtKb(freed)} across ${closed.length}</span></div>
      ${hbars(recent.map((e) => ({ label: e.title || e.appName, title: e.appName, value: e.memKb || 0, color: appColor(e.app) })), fmtKb)}
    </div>
    <div class="chart-card">
      <div class="head"><h2>Freed by app</h2><span class="muted">${closed.filter((e) => e.status === "hibernated").length} still closed</span></div>
      ${hbars(Object.entries(byApp).sort((a, b) => b[1] - a[1]).map(([label, value]) => ({ label, value, color: appColor(closed.find((e) => e.appName === label)?.app) })), fmtKb)}
    </div>`;
  const q = $("#hSearch").value.trim().toLowerCase();
  const showResumed = $("#hShowResumed").checked;
  const whereClosed = (e) => e.whereLabel || (e.rexSessionLabel ? `${e.rexSessionLabel} › W${e.rexWindowIndex}` : e.host || shortPath(e.cwd) || "unknown");
  const list = h.history.filter((e) => (showResumed || e.status === "hibernated") && (!q || `${e.title} ${e.cwd} ${e.appName} ${e.rexSessionLabel} ${e.whereLabel || ""} ${e.rexBlockTitle || ""} ${e.sessionId}`.toLowerCase().includes(q)));
  $("#hEmpty").hidden = list.length > 0;
  const dbNote = $("#hDb");
  if (dbNote) dbNote.textContent = h.dbPath ? `Saved on this computer in ${h.dbPath}` : "";
  let lastDay = "";
  $("#historyList").innerHTML = list
    .map((e) => {
      const day = new Date(e.hibernatedAt).toDateString();
      const header = day !== lastDay ? `<div class="day">${day === new Date().toDateString() ? "Today" : esc(day)}</div>` : "";
      lastDay = day;
      const resumed = e.status === "resumed";
      const closedAt = new Date(e.hibernatedAt).toLocaleString();
      const ranFor = e.startedAt ? dur(e.hibernatedAt - e.startedAt) : null;
      return `${header}<div class="hcard ${resumed ? "resumed" : ""}" data-id="${esc(e.id)}">
        <span class="dot" style="background:${appColor(e.app)}"></span>
        <div class="main">
          <div class="htitle">${esc(e.title)}</div>
          <div class="meta" title="${esc(e.cwd)}">${esc(e.appName)}${e.pid ? ` · pid ${e.pid}` : ""} · ${esc(shortPath(e.cwd))}</div>
          <div class="meta">Was running in ${esc(whereClosed(e))}${e.rexBlockTitle && e.rexBlockTitle !== e.title && e.rexBlockTitle !== e.appName && !e.rexBlockTitle.endsWith(e.title) ? ` · ${esc(e.rexBlockTitle)}` : ""}${e.blockClosed ? " · Rex block closed" : ""}</div>
          <div class="meta">${resumed ? `Reopened ${new Date(e.resumedAt).toLocaleString()}` : `${e.trigger === "auto" ? "Auto-closed" : "Closed"} ${esc(closedAt)}`} · idle ${dur(e.hibernatedAt - e.lastActiveAt)} before closing${ranFor ? ` · ran ${ranFor}` : ""} · freed ${fmtKb(e.memKb)}</div>
        </div>
        <div class="btns">
          <button class="btn ${resumed ? "" : "primary"}" data-h="resume">${resumed ? "Open again" : "▶ Resume"}</button>
          <button class="btn ghost" data-h="copy" title="${esc(e.resumeCmd.join(" "))}">Copy command</button>
          <button class="btn ghost" data-h="remove" title="Remove from history (the conversation itself is kept)">✕</button>
        </div>
      </div>`;
    })
    .join("");
  $("#hibLog").innerHTML = h.log.length
    ? h.log.map((l) => {
        const bits = [l.appName, l.title, l.whereLabel, l.cwd ? shortPath(l.cwd) : ""].filter(Boolean);
        const detail = bits.length && bits.some((b) => !String(l.text).includes(b)) ? `<div class="muted">${esc(bits.join(" · "))}</div>` : "";
        return `<div><div>${new Date(l.at).toLocaleString()} · ${esc(l.text)}</div>${detail}</div>`;
      }).join("")
    : `<div>No activity yet.</div>`;
}

function refillWhen(iso) {
  if (!iso) return "Refill time unknown";
  const at = Date.parse(iso);
  if (!Number.isFinite(at)) return "Refill time unknown";
  const when = new Date(at).toLocaleString([], { weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
  const left = at - Date.now();
  if (left <= 0) return `Refill due · ${when}`;
  return `Refills ${when} · in ${dur(left)}`;
}

function renderTokenHome() {
  const el = $("#tokenHome");
  const notices = S.tokens?.notices || [];
  if (!notices.length) {
    el.hidden = true;
    el.innerHTML = "";
    return;
  }
  el.hidden = false;
  el.innerHTML = `
    <div class="head"><h2>Token refill</h2><span class="muted">High usage, or weekly room still left</span></div>
    <div class="token-home-grid">${notices.map((n) => {
      const left = Math.max(0, n.percentLeft ?? (100 - n.percent));
      const used = Math.min(100, Math.max(0, n.percent || 0));
      const tone = n.kind === "refill" && (n.severity === "critical" || used >= 90) ? "critical" : n.kind === "refill" ? "warning" : "";
      const value = n.kind === "weekly" ? `${left.toFixed(left >= 10 ? 0 : 1)}% left` : used >= 100 ? "Limit reached" : `${Math.round(used)}% used`;
      const detail = n.kind === "weekly"
        ? `${esc(n.label)} · ${Math.round(used)}% used`
        : `${esc(n.label)} · ${left.toFixed(1)}% left`;
      return `<article class="tile token-notice ${tone}">
        <div class="label"><span class="dot" style="background:${appColor(n.app)}"></span>${esc(n.appName)} · ${esc(n.plan)}</div>
        <div class="value">${esc(value)}</div>
        <div class="meter" title="${esc(n.label)}"><span style="width:${used}%"></span></div>
        <div class="sub">${detail}</div>
        <div class="sub refill">${esc(refillWhen(n.resetsAt))}</div>
      </article>`;
    }).join("")}</div>`;
}

function renderTokens() {
  const t = S.tokens;
  if (!t) return;
  renderTokenHome();
  $("#tokCount").textContent = (t.agents || []).length || "";
  $("#planLimits").innerHTML = (t.plans || []).map((p) => {
    const worst = [...(p.bars || [])].sort((a, b) => b.percent - a.percent)[0];
    const tone = worst && (worst.severity === "critical" || worst.percent >= 90) ? "critical" : worst && (worst.severity === "warning" || worst.percent >= 75) ? "warning" : "";
    const bars = (p.bars || []).map((b) => {
      const barTone = b.severity === "critical" || b.percent >= 90 ? "critical" : b.severity === "warning" || b.percent >= 75 ? "warning" : "";
      const reset = b.resetsAt ? ` · resets ${new Date(b.resetsAt).toLocaleString()}` : "";
      return `<div class="limit-line ${barTone}">
        <div class="label">${esc(b.label)} · ${Math.round(b.percent)}% used</div>
        <div class="meter" title="${esc(b.label)}"><span style="width:${Math.min(100, Math.max(0, b.percent))}%"></span></div>
        <div class="sub">${b.percent >= 100 ? "Limit reached" : `${Math.max(0, 100 - b.percent).toFixed(1)}% left`}${esc(reset)}</div>
      </div>`;
    }).join("");
    const when = p.fetchedAt ? `Updated ${new Date(p.fetchedAt).toLocaleString()}` : "";
    return `<article class="plan-card">
      <div class="head"><h2>${esc(p.appName)}</h2><span class="muted">${esc(p.plan)}</span></div>
      <div class="plan-body">
        ${worst ? ring(worst.percent, tone) : `<div class="ring" style="display:grid;place-items:center;color:var(--text-secondary);font-size:12px;text-align:center">No meter</div>`}
        <div>
          <div class="sub">${esc(p.detail || "")}${p.detail && when ? " · " : ""}${esc(when)}</div>
          ${bars}
          ${p.note ? `<div class="sub">${esc(p.note)}</div>` : ""}
        </div>
      </div>
    </article>`;
  }).join("");
  const rows = t.agents || [];
  const charted = rows.filter((a) => a.tokens).sort((a, b) => b.tokens.total - a.tokens.total);
  $("#tokenCharts").innerHTML = `
    <div class="chart-card chart-wide">
      <div class="head"><h2>Tokens by running agent</h2><span class="muted">input, output, and cache</span></div>
      ${hbars(charted.map((a) => ({
        label: `${a.appName} · ${a.title}`,
        title: a.tokens.model || a.title,
        value: a.tokens.total,
        parts: [
          { value: a.tokens.input || 0, color: "var(--s1)" },
          { value: a.tokens.output || 0, color: "var(--s2)" },
          { value: (a.tokens.cacheRead || 0) + (a.tokens.cacheWrite || 0), color: "var(--s3)" },
        ],
      })), fmtTok)}
      <div class="legend"><span><i style="background:var(--s1)"></i>input</span><span><i style="background:var(--s2)"></i>output</span><span><i style="background:var(--s3)"></i>cache</span></div>
    </div>`;
  $("#tokEmpty").hidden = rows.length > 0;
  $("#tokenRows").innerHTML = rows.map((a) => {
    const u = a.tokens;
    if (!u) return `<tr><td data-label="Agent"><div class="agent-name"><span class="dot" style="background:${appColor(a.app)}"></span>${esc(a.appName)}</div><div class="agent-sub">${esc(a.title)}</div></td><td class="tok-note muted" colspan="6">${esc(a.note || "No token record")}</td></tr>`;
    return `<tr>
      <td data-label="Agent"><div class="agent-name"><span class="dot" style="background:${appColor(a.app)}"></span>${esc(a.appName)} <span class="muted" style="font-weight:400;font-size:12px">pid ${a.pid}</span></div><div class="agent-sub" title="${esc(a.title)}">${esc(a.title)}</div></td>
      <td data-label="Model">${esc(u.model || "—")}</td>
      <td class="num" data-label="Input">${fmtTok(u.input)}</td>
      <td class="num" data-label="Output">${fmtTok(u.output)}</td>
      <td class="num" data-label="Cache" title="read ${u.cacheRead} · write ${u.cacheWrite}">${fmtTok((u.cacheRead || 0) + (u.cacheWrite || 0))}</td>
      <td class="num" data-label="Total">${fmtTok(u.total)}</td>
      <td class="num" data-label="Cost">${u.cost == null ? "—" : `$${Number(u.cost).toFixed(2)}`}</td>
    </tr>`;
  }).join("");
}

$("#historyList").addEventListener("click", async (ev) => {
  const btn = ev.target.closest("[data-h]");
  if (!btn) return;
  const id = btn.closest(".hcard").dataset.id;
  const e = S.hib.history.find((x) => x.id === id);
  if (btn.dataset.h === "resume") {
    btn.disabled = true;
    btn.textContent = "Opening…";
    try {
      await post("/api/hibernate/resume", { id });
      toast(`Reopened “${e.title}” in a new Rex window`);
      S.hib = await fetch("/api/hibernate").then((x) => x.json());
      renderHistory();
    } catch (err) {
      toast(`Couldn't resume: ${err.message}`);
      btn.disabled = false;
    }
  } else if (btn.dataset.h === "copy") {
    const cmd = `cd ${JSON.stringify(e.cwd)} && ${e.resumeCmd.join(" ")}`;
    await navigator.clipboard?.writeText(cmd).catch(() => {});
    toast(`Copied: ${cmd}`);
  } else if (btn.dataset.h === "remove") {
    if (!(await confirmBox("Remove from history?", `<p>“${esc(e.title)}” is removed from this list. The conversation itself isn't deleted, so you can still open it with <code>${esc(e.resumeCmd.join(" "))}</code>.</p>`, "Remove"))) return;
    await post("/api/hibernate/remove", { id });
    S.hib.history = S.hib.history.filter((x) => x.id !== id);
    renderHib();
  }
});

$("#hibBar").addEventListener("change", (e) => {
  const id = e.target.id;
  if (id === "cfgEnabled") setCfg({ enabled: e.target.checked });
  if (id === "cfgDry") setCfg({ dryRun: e.target.checked });
  if (id === "cfgBlock") setCfg({ closeBlock: e.target.checked });
  if (id === "cfgHours") {
    const v = parseFloat(e.target.value);
    if (v >= 0.25 && v <= 168) setCfg({ idleHours: v });
    else toast("Enter between 0.25 and 168 hours");
  }
});

document.querySelector(".tabs").addEventListener("click", (e) => {
  const b = e.target.closest("button[data-tab]");
  if (!b) return;
  S.tab = b.dataset.tab;
  document.querySelectorAll(".tabs button").forEach((x) => x.classList.toggle("on", x === b));
  $("#tab-live").hidden = S.tab !== "live";
  $("#tab-tokens").hidden = S.tab !== "tokens";
  $("#tab-history").hidden = S.tab !== "history";
  history.replaceState(null, "", S.tab === "live" ? location.pathname : `#${S.tab}`);
  if (S.tab === "history") renderHistory();
  if (S.tab === "tokens") renderTokens();
});
["#hSearch", "#hShowResumed"].forEach((x) => $(x).addEventListener("input", () => S.hib && renderHistory()));
$("#tokenHome").addEventListener("click", () => document.querySelector('.tabs button[data-tab="tokens"]').click());
if (location.hash === "#history" || location.hash === "#tokens") setTimeout(() => document.querySelector(`.tabs button[data-tab="${location.hash.slice(1)}"]`).click());

// ---------------------------------------------------------------- tooltip
function showTip(e, html) {
  const t = $("#tooltip");
  t.innerHTML = html;
  t.hidden = false;
  const x = Math.min(e.clientX + 14, window.innerWidth - t.offsetWidth - 8);
  t.style.left = `${x}px`;
  t.style.top = `${e.clientY + 14}px`;
}
const hideTip = () => ($("#tooltip").hidden = true);

// ---------------------------------------------------------------- events
$("#rows").addEventListener("click", (e) => {
  const card = e.target.closest("[data-key]");
  if (!card) return;
  const a = agentByKey(card.dataset.key);
  const act = e.target.closest("[data-act]")?.dataset.act;
  if (act === "kill") return stopAgent(a);
  if (act === "jump") return jump(a);
  openDrawer(card.dataset.key);
});
$("#liveCharts").addEventListener("click", (e) => {
  const bar = e.target.closest(".hbar[data-key]");
  if (bar) openDrawer(bar.dataset.key);
});
$("#rows").addEventListener("mousemove", (e) => {
  const cell = e.target.closest(".sparkcell");
  if (!cell) return hideTip();
  const a = agentByKey(cell.dataset.key);
  const h = a?.history ?? [];
  if (h.length < 2) return hideTip();
  const d = h[h.length - 1].mem - h[0].mem;
  const vals = h.map((p) => p.mem);
  showTip(e, `Last ${dur(h[h.length - 1].t - h[0].t)}<br>now <b>${fmtKb(h[h.length - 1].mem)}</b> · change ${d >= 0 ? "+" : "−"}${fmtKb(Math.abs(d))}<br>min ${fmtKb(Math.min(...vals))} · max ${fmtKb(Math.max(...vals))}`);
});
$("#rows").addEventListener("mouseleave", hideTip);

$("#dBody").addEventListener("click", (e) => {
  const a = S.detail;
  if (!a) return;
  const act = e.target.closest("[data-dact]")?.dataset.dact;
  if (act === "jump") return jump(a);
  if (act === "peek") return peek(a);
  if (act === "term") return stopAgent(a, "TERM");
  if (act === "kill") return stopAgent(a, "KILL");
  if (act === "close") return closeBlock(a);
  if (act === "hibernate") return hibernateNow(a);
  if (act === "keep") return keepAlive(a, a.plan.state !== "kept");
  const kc = e.target.closest("[data-kill-comp]");
  if (kc) {
    const [pid, st] = kc.dataset.killComp.split(":").map(Number);
    return killComponent(pid, st, kc.dataset.label, +kc.dataset.n, +kc.dataset.kb);
  }
});

$("#appFilters").addEventListener("click", (e) => {
  const b = e.target.closest("button[data-app]");
  if (!b) return;
  const app = b.dataset.app;
  S.appFilter.has(app) ? S.appFilter.delete(app) : S.appFilter.add(app);
  render();
});
["#search", "#idleOnly", "#sortBy"].forEach((s) => $(s).addEventListener("input", () => S.snap && renderRows()));
$("#dClose").onclick = closeDrawer;
$("#pauseBtn").onclick = () => {
  S.paused = !S.paused;
  $("#pauseBtn").textContent = S.paused ? "Resume" : "Pause";
};
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    if (!$("#modal").hidden) $("#mCancel").click();
    else if (S.sel) closeDrawer();
  }
});

poll();
// A link from Rex may reuse an open tab with a new hash: follow it.
addEventListener("hashchange", () => {
  if (/^#(agent|block)=/.test(location.hash)) {
    S.sel = null;
    poll.didHash = false;
  }
});
addEventListener("resize", () => {
  if (!S.snap) return;
  render();
  if (S.detail) renderDrawer();
  if (S.tab === "history") renderHistory();
  if (S.tab === "tokens") renderTokens();
});
