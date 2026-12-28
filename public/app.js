// Agent Monitor UI - vanilla JS, polls /api/snapshot every 2s.
const $ = (s) => document.querySelector(s);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
const H = { "content-type": "application/json", "x-rex-agents": "1" };

// Fixed app -> categorical slot (color follows the app, never its rank).
const APP_SLOT = { "claude-code": 2, opencode: 1, codex: 3, grok: 4, gemini: 5, aider: 6, "t3-code": 3, "cursor-agent": 8, goose: 6, amp: 8, copilot: 6, antigravity: 5, kiro: 7, "kiro-cli": 7 };
const appColor = (app) => `var(--s${APP_SLOT[app] ?? 8})`;
// The agent's own logo from logos.js; an app without one gets two letters.
const mark = (app) => (Object.hasOwn(LOGOS, app) ? `<img class="brand" src="${LOGOS[app]}" alt="">` : esc(String(app || "?").slice(0, 1).toUpperCase() + String(app || "").slice(1, 2)));
// Small version for chips and names; falls back to the app's color dot.
const badge = (app) => (Object.hasOwn(LOGOS, app) ? mark(app) : swatch(appColor(app)));
const avatar = (app, cls = "") => `<span class="ava ${cls}" aria-hidden="true">${mark(app)}</span>`;
const LVL_IC = { info: "ℹ", warning: "⚠", serious: "▲", critical: "⛔" };
const STATES = { all: "All", working: "Working", idle: "Idle" };

const S = {
  snap: null, paused: false, sel: null, detail: null, peek: null, peekKey: null, hib: null, tokens: null, tab: "live", busy: {},
  appFilter: new Set(), state: "all", metric: "mem", hl: null, order: [],
  tokSort: "total", hApp: null, hOpen: new Set(),
};

// ---------------------------------------------------------------- format
const fmtKb = (kb) => (kb >= 1048576 ? `${(kb / 1048576).toFixed(1)} GB` : kb >= 1024 ? `${Math.round(kb / 1024)} MB` : `${Math.round(kb)} KB`);
const fmtTok = (n) => (n >= 1e6 ? `${(n / 1e6).toFixed(1)}M` : n >= 1e3 ? `${(n / 1e3).toFixed(n >= 1e4 ? 0 : 1)}k` : `${Math.round(n || 0)}`);
const fmtPct = (p) => (p >= 10 ? Math.round(p) : p.toFixed(1)) + "%";
const dur = (ms) => {
  // Round once at the smallest unit shown, so 6d 23h 59m never prints as "6d 24h".
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.round(s / 60);
  if (m < 60) return `${m}m`;
  if (m < 1440) return `${Math.floor(m / 60)}h${m % 60 ? ` ${m % 60}m` : ""}`;
  const h = Math.round(m / 60);
  return `${Math.floor(h / 24)}d${h % 24 ? ` ${h % 24}h` : ""}`;
};
const clock = (t) => new Date(t).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
const idleMs = (a) => (a.rex?.appState && a.rex.appState !== "working" && a.rex.appUpdatedAt ? Date.now() - Date.parse(a.rex.appUpdatedAt) : 0);
const narrowScreen = () => window.matchMedia("(max-width: 720px)").matches;
const canHover = window.matchMedia("(hover: hover)");
const calm = window.matchMedia("(prefers-reduced-motion: reduce)");
const isService = (a) => a.kind === "service";
const stateOf = (a) => (isService(a) ? "service" : !a.rex?.appState ? "unknown" : a.rex.appState === "working" ? "working" : "idle");
const where = (a) => a.host || (a.rex ? `${a.rex.sessionLabel} › W${a.rex.windowIndex}` : isService(a) ? "Background service" : "Outside Rex");
const shortPath = (p) => (p || "").replace(/^\/home\/[^/]+/, "~");
const folder = (p) => shortPath(p).replace(/^~$/, "").split("/").pop();
const unique = (list) => [...new Set(list.filter(Boolean))];
// What the agent is doing beats which program it is; fall back to the app name.
// A block title that's only a shell prompt ("user@host:~/dir") says neither.
const notPrompt = (t) => (/^\S+@\S+:/.test(t || "") ? "" : t);
const titleOf = (a) => notPrompt(a.plan?.title) || a.rex?.appMsg || notPrompt(a.rex?.title?.replace(/^[^\w~/]+\s*/, "")) || a.appName;
// Tooltip content travels as an attribute; `html` must already have its data escaped.
const tip = (html) => `data-tip="${esc(html)}"`;
const swatch = (color) => `<i class="dot" style="background:${color}"></i>`;

// ---------------------------------------------------------------- DOM patching
// Update the page in place rather than replacing it, so hover, focus and CSS
// transitions survive each poll. Siblings are matched by data-key, else by position.
function morph(el, html) {
  const t = document.createElement("template");
  t.innerHTML = html;
  patch(el, t.content);
}
const keyOf = (n) => n.dataset?.key;
function patch(from, to) {
  const next = [...to.childNodes];
  const wanted = new Set(next.map(keyOf).filter(Boolean));
  const keyed = new Map();
  for (const c of [...from.children]) {
    if (!keyOf(c)) continue;
    if (wanted.has(keyOf(c))) keyed.set(keyOf(c), c);
    else c.remove();
  }
  let cur = from.firstChild;
  for (const n of next) {
    const m = keyOf(n) ? keyed.get(keyOf(n)) : cur && !keyOf(cur) ? cur : null;
    if (!m || m.nodeName !== n.nodeName) { from.insertBefore(n, cur); continue; }
    if (m === cur) cur = cur.nextSibling;
    else from.insertBefore(m, cur);
    sync(m, n);
  }
  while (cur) { const x = cur.nextSibling; cur.remove(); cur = x; }
}
function sync(a, b) {
  if (a.nodeType !== 1) { if (a.nodeValue !== b.nodeValue) a.nodeValue = b.nodeValue; return; }
  if (a.hasAttribute("data-keep")) return;
  for (const { name, value } of [...b.attributes]) if (a.getAttribute(name) !== value) a.setAttribute(name, value);
  for (const { name } of [...a.attributes]) if (!b.hasAttribute(name) && !(name === "open" && a.nodeName === "DETAILS")) a.removeAttribute(name);
  if (a.nodeName === "INPUT") {
    if (a.type === "checkbox") a.checked = b.hasAttribute("checked");
    else if (a !== document.activeElement) a.value = b.getAttribute("value") ?? "";
  }
  patch(a, b);
}
// Same, but keyed children glide to their new position when the order changes.
function morphList(el, html) {
  const top = new Map([...el.children].map((c) => [c, c.offsetTop]));
  morph(el, html);
  if (calm.matches) return;
  for (const c of el.children) {
    const d = top.has(c) ? top.get(c) - c.offsetTop : 0;
    if (d) c.animate([{ transform: `translateY(${d}px)` }, { transform: "none" }], { duration: 320, easing: "cubic-bezier(.2,.8,.2,1)" });
  }
}

// ---------------------------------------------------------------- data
async function getJson(path) {
  const r = await fetch(path);
  if (!r.ok) throw new Error(`${r.status} ${r.statusText}`);
  return r.json();
}

// Secondary panels load independently: if a plan probe or the History query is
// slow, the live view still renders and stays interactive.
async function refreshAux(path, key) {
  if (S.busy[key]) return;
  S.busy[key] = true;
  try {
    S[key] = await getJson(path);
    if (key === "hib") renderHib();
    else { renderLimits(); renderTokens(); }
  } catch (_) {
    // Keep showing the last good data; the next poll retries.
  } finally {
    S.busy[key] = false;
  }
}

async function poll() {
  if (!S.paused && !S.busy.snap) {
    S.busy.snap = true;
    try {
      S.snap = await getJson("/api/snapshot");
      setLive("live");
      render();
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
      refreshAux("/api/hibernate", "hib");
      refreshAux("/api/tokens", "tokens");
    } catch (e) {
      setLive("offline");
    } finally {
      S.busy.snap = false;
    }
  }
  setTimeout(poll, 2000);
}

async function loadDetail() {
  const key = S.sel;
  const r = await fetch(`/api/agent/${key}`);
  const detail = r.ok ? await r.json() : null;
  if (S.sel !== key) return; // another agent was opened meanwhile
  S.detail = detail;
  if (detail) renderDrawer();
  else morph($("#dBody"), `<p class="empty">This agent has exited. If it had a conversation, it's in History.</p>`);
}

function setLive(state) {
  if (S.paused) state = "paused";
  const b = $("#pauseBtn"), rex = S.snap?.rex;
  b.dataset.state = state;
  $("#pauseText").textContent = { live: "Live", paused: "Paused", offline: "Offline" }[state];
  b.setAttribute("aria-label", state === "paused" ? "Resume live updates" : "Pause live updates");
  b.dataset.tip = [
    state === "offline" ? "Can't reach the monitor server. Retrying." : state === "paused" ? "Click to resume" : "Click to pause",
    S.snap && `Updated ${esc(new Date(S.snap.at).toLocaleTimeString())}`,
    rex && (rex.ok ? `Rex connected, ${rex.blocks} blocks` : `Rex unavailable. ${esc(rex.error || "")}`),
  ].filter(Boolean).join("<br>");
}

// ---------------------------------------------------------------- charts
// Nested rings, one per limit; the arc is what's left, so it drains like a battery.
function rings(bars, center) {
  const list = bars.slice(0, 3);
  return `<svg class="rings" viewBox="0 0 92 92" aria-hidden="true">${list.map((b, i) => {
    const r = 41 - i * 8, c = 2 * Math.PI * r;
    return `<g class="${toneOf(b)}"><circle class="track" cx="46" cy="46" r="${r}"/><circle class="val" cx="46" cy="46" r="${r}" style="--len:${c.toFixed(1)};stroke-dashoffset:${(c * (1 - leftOf(b) / 100)).toFixed(1)}" ${leftOf(b) <= 0 ? 'visibility="hidden"' : ""}/></g>`;
  }).join("")}<text x="46" y="50.5" text-anchor="middle">${center}</text></svg>`;
}

// Every sample shares one timestamp across agents, so agents that just started
// add to the total from then on instead of shortening the whole chart.
function combinedHistory(agents) {
  const at = new Map();
  for (const a of agents) for (const p of a.history || []) {
    const x = at.get(p.t) || { t: p.t, mem: 0, cpu: 0 };
    x.mem += p.mem;
    x.cpu += p.cpu || 0;
    at.set(p.t, x);
  }
  return [...at.values()].sort((a, b) => a.t - b.t);
}

function niceMax(v, metric) {
  const unit = metric === "cpu" ? 1 : v > 1048576 ? 1048576 : 1024;
  const x = Math.max(v / unit, metric === "cpu" ? 10 : 1), p = 10 ** Math.floor(Math.log10(x));
  return [1, 2, 3, 4, 5, 6, 8, 10].find((m) => m * p >= x) * p * unit;
}

const fmtMetric = (v, metric) => (metric === "cpu" ? fmtPct(v) : fmtKb(v));

function trend(hist, metric, width, height) {
  if (!hist || hist.length < 2) return `<div class="trend" style="height:${height}px"><p class="empty">Collecting samples…</p></div>`;
  // Use the real pixel width so axis text is never stretched.
  const W = Math.max(240, Math.round(width)), L = 52, R = 8, T = 8, B = 20;
  const max = niceMax(Math.max(...hist.map((p) => p[metric])), metric);
  const t0 = hist[0].t, t1 = hist[hist.length - 1].t;
  const x = (t) => L + ((t - t0) / Math.max(t1 - t0, 1)) * (W - L - R);
  const y = (v) => T + (1 - v / max) * (height - T - B);
  const label = (v) => (metric === "cpu" ? `${v}%` : v === 0 ? "0" : fmtKb(v));
  const path = hist.map((p, i) => `${i ? "L" : "M"}${x(p.t).toFixed(1)},${y(p[metric]).toFixed(1)}`).join("");
  const last = hist[hist.length - 1];
  const name = metric === "cpu" ? "CPU" : "Memory";
  return `<div class="trend"><svg viewBox="0 0 ${W} ${height}" style="height:${height}px" role="img" aria-label="${name} over the last ${dur(t1 - t0)}, now ${fmtMetric(last[metric], metric)}">
    <g class="axis">${[0, max / 2, max].map((v) => `<line x1="${L}" x2="${W - R}" y1="${y(v)}" y2="${y(v)}"/><text x="${L - 8}" y="${y(v) + 4}" text-anchor="end">${label(v)}</text>`).join("")}
      <text x="${L}" y="${height - 3}">${dur(t1 - t0)} ago</text><text x="${W - R}" y="${height - 3}" text-anchor="end">now</text></g>
    <path class="area" d="${path}L${x(t1)},${y(0)}L${L},${y(0)}Z"/>
    <path class="line" d="${path}"/>
    <g class="xhair" data-keep visibility="hidden"><line y1="${T}" y2="${height - B}"/><circle r="4.5"/></g>
  </svg></div>`;
}

function bindTrend(root, hist, metric) {
  const svg = root.querySelector(".trend svg");
  if (!svg || hist.length < 2) return;
  const xh = svg.querySelector(".xhair"), W = svg.viewBox.baseVal.width, Hh = svg.viewBox.baseVal.height;
  const t0 = hist[0].t, t1 = hist[hist.length - 1].t, max = niceMax(Math.max(...hist.map((p) => p[metric])), metric);
  // Handler properties, not listeners: this runs again on every render.
  svg.onpointermove = (e) => {
    const rect = svg.getBoundingClientRect();
    const f = Math.min(1, Math.max(0, (((e.clientX - rect.left) / rect.width) * W - 52) / (W - 60)));
    const t = t0 + f * (t1 - t0);
    const p = hist.reduce((a, b) => (Math.abs(b.t - t) < Math.abs(a.t - t) ? b : a));
    const px = 52 + ((p.t - t0) / Math.max(t1 - t0, 1)) * (W - 60);
    xh.querySelector("line").setAttribute("x1", px);
    xh.querySelector("line").setAttribute("x2", px);
    xh.querySelector("circle").setAttribute("cx", px);
    xh.querySelector("circle").setAttribute("cy", 8 + (1 - p[metric] / max) * (Hh - 28));
    xh.setAttribute("visibility", "visible");
    showTip(e, `<b>${fmtMetric(p[metric], metric)}</b><br>${esc(new Date(p.t).toLocaleTimeString())}`);
  };
  svg.onpointerleave = () => { xh.setAttribute("visibility", "hidden"); hideTip(); };
}

function sparkline(hist, color, w = 96, h = 28) {
  if (!hist || hist.length < 2) return `<svg class="spark" width="${w}" height="${h}"></svg>`;
  const vals = hist.map((p) => p.mem);
  const min = Math.min(...vals), max = Math.max(...vals);
  const span = Math.max(max - min, max * 0.15, 10240); // don't amplify a few MB of noise into a cliff
  const pts = vals.map((v, i) => `${((i / (vals.length - 1)) * (w - 10) + 4).toFixed(1)},${(h - 5 - ((v - min) / span) * (h - 10)).toFixed(1)}`);
  const [cx, cy] = pts[pts.length - 1].split(",");
  return `<svg class="spark" width="${w}" height="${h}" style="color:${color}" aria-hidden="true"><polyline points="${pts.join(" ")}"/><circle cx="${cx}" cy="${cy}" r="3"/></svg>`;
}

// ---------------------------------------------------------------- live: overview
function render() {
  const agents = S.snap.agents.filter((a) => !isService(a));
  $("#liveCount").textContent = agents.length;
  if (S.tab !== "live") return;
  renderUsage();
  renderLimits();

  // The overview already shows the total, so skip the server's sentence about it.
  morph($("#insights"), S.snap.insights
    .filter((i) => !(i.level === "info" && /together/.test(i.text)))
    .map((i) => `<div class="insight lvl-${i.level}"><span class="ic" aria-hidden="true">${LVL_IC[i.level]}</span><span>${esc(i.text)}</span>${/have been idle|has been idle/.test(i.text) ? `<button class="link" data-show-idle>Show idle</button>` : ""}</div>`)
    .join(""));

  const count = { all: S.snap.agents.length, working: 0, idle: 0 };
  for (const a of agents) if (stateOf(a) in count) count[stateOf(a)]++;
  morph($("#stateFilters"), Object.entries(STATES).map(([k, label]) => `<button data-state="${k}" class="${S.state === k ? "on" : ""}" aria-pressed="${S.state === k}">${label} <span class="count">${count[k]}</span></button>`).join(""));

  const apps = new Map(S.snap.agents.map((a) => [a.app, a.appName]));
  for (const app of S.appFilter) if (!apps.has(app)) S.appFilter.delete(app); // never filter by an app that's gone
  morph($("#appFilters"), apps.size < 2 ? "" : [...apps].sort((x, y) => x[1].localeCompare(y[1])).map(([app, name]) =>
    `<button data-key="${esc(app)}" class="chip ${S.appFilter.has(app) ? "on" : ""}" aria-pressed="${S.appFilter.has(app)}">${badge(app)}${esc(name)}</button>`).join(""));

  renderRows();
}

function agentTip(a) {
  return `<b>${esc(titleOf(a))}</b><br>${esc(unique([a.appName, where(a)]).join(" · "))}<br>${fmtKb(a.pssKb)} · ${fmtPct(a.cpuPct)} CPU`;
}

function renderUsage() {
  const el = $("#usage"), sys = S.snap.system, cpu = S.metric === "cpu";
  // Grouped by app, then age: segments keep their place while sizes change.
  const list = [...S.snap.agents].sort((a, b) => a.app.localeCompare(b.app) || a.startedAt - b.startedAt);
  const val = (a) => (cpu ? a.cpuPct : a.pssKb);
  const sum = list.reduce((s, a) => s + val(a), 0);
  const total = cpu ? Math.max(sum, 0.01) : sys.totalKb;
  const other = cpu ? 0 : Math.max(0, sys.totalKb - sys.availKb - sum);
  const freePct = sys.availKb / sys.totalKb;
  const tone = cpu ? "" : freePct < 0.1 ? "critical" : freePct < 0.2 ? "warning" : "";
  const swapUsed = sys.swapTotalKb - sys.swapFreeKb;
  const width = Math.max(240, el.clientWidth - (narrowScreen() ? 32 : 48));

  const seg = (a) => {
    const share = val(a) / total;
    // Logo only, where it fits; the name is in the tooltip.
    const icon = share * width < 21 ? "" : `<span class="seg-icon">${mark(a.app)}</span>`;
    return `<button class="seg-part" data-key="${a.key}" style="flex-grow:${(share * 1000).toFixed(2)};background:${appColor(a.app)}" aria-label="${esc(`${titleOf(a)}, ${fmtMetric(val(a), S.metric)}`)}" ${tip(agentTip(a))}>${icon}</button>`;
  };
  const rest = (key, kb, label) => (kb > 0 ? `<span class="seg-part ${key}" data-key="${key}" style="flex-grow:${((kb / total) * 1000).toFixed(2)}" ${tip(`<b>${label}</b><br>${fmtKb(kb)}`)}></span>` : "");

  const hist = combinedHistory(S.snap.agents);
  morph(el, `
    <div class="usage-head">
      <div class="big ${tone}" ${tip(cpu ? `Load average ${sys.load1.toFixed(2)}` : `${fmtKb(sys.totalKb - sys.availKb)} in use<br>Swap: ${sys.swapTotalKb ? `${fmtKb(swapUsed)} of ${fmtKb(sys.swapTotalKb)}` : "none"}`)}>
        <strong>${cpu ? (sum / 100).toFixed(1) : fmtKb(sys.availKb)}</strong>
        <span>${cpu ? `of ${sys.cpus} CPU cores in use by agents` : `free of ${fmtKb(sys.totalKb)}`}${tone ? ` · ${LVL_IC[tone]} low` : ""}</span>
      </div>
      <div class="seg" role="group" aria-label="Measure">
        <button data-metric="mem" class="${cpu ? "" : "on"}" aria-pressed="${!cpu}">Memory</button>
        <button data-metric="cpu" class="${cpu ? "on" : ""}" aria-pressed="${cpu}">CPU</button>
      </div>
    </div>
    <div class="seg-bar">${list.filter((a) => val(a) > 0).map(seg).join("")}${rest("other", other, "Everything else")}${cpu ? "" : rest("free", sys.availKb, "Free")}</div>
    <div class="cap">${cpu ? "100% is one core" : `Agents' memory <b>${fmtKb(sum)}</b>`}</div>
    ${trend(hist, S.metric, width, 132)}`);
  bindTrend(el, hist, S.metric);
  highlight(S.hl);
}

const leftOf = (b) => Math.min(100, Math.max(0, 100 - (b.percent || 0)));
const toneOf = (b) => (b.severity === "critical" || b.percent >= 90 ? "critical" : b.severity === "warning" || b.percent >= 75 ? "warning" : "");
// Rounding must not turn "almost full" into full, or "almost out" into empty.
const leftText = (b) => { const l = leftOf(b); return `${l > 0 && l < 1 ? "<1" : l > 99 && l < 100 ? 99 : Math.round(l)}%`; };
function refill(iso) {
  const at = Date.parse(iso || "");
  if (!Number.isFinite(at)) return null;
  return { text: at <= Date.now() ? "Refill due" : `Refills in ${dur(at - Date.now())}`, at: new Date(at).toLocaleString([], { weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" }) };
}
// The limit you'd hit first; on a tie, one with a known refill time.
const tightest = (p) => [...p.bars].sort((a, b) => b.percent - a.percent || !!b.resetsAt - !!a.resetsAt)[0];

function renderLimits() {
  if (!S.tokens || S.tab !== "live") return;
  const plans = (S.tokens.plans || []).filter((p) => p.bars?.length);
  $("#limits").hidden = !plans.length;
  $("#hero").classList.toggle("solo", !plans.length);
  morph($("#limits"), `<h2>Limits left</h2><div class="limit-grid">${plans.map((p) => {
    const b = tightest(p), tone = toneOf(b), r = refill(b.resetsAt);
    const info = `<b>${esc(unique([p.appName, p.plan]).join(" · "))}</b>${p.bars.map((x) => `<br>${esc(x.label)}: ${leftText(x)} left${refill(x.resetsAt) ? `, ${esc(refill(x.resetsAt).at)}` : ""}`).join("")}`;
    return `<button class="limit" data-key="${esc(p.app)}" ${tip(info)} aria-label="${esc(`${p.appName}: ${leftText(b)} left of ${b.label}`)}">
      ${rings(p.bars, leftText(b))}
      <span class="limit-text"><span class="limit-name">${badge(p.app)}${esc(p.appName)}</span>
      <span class="limit-sub ${tone}">${leftOf(b) <= 0 ? "⛔ Limit reached<br>" : tone ? `${LVL_IC[tone]} Running low<br>` : ""}${r ? r.text : esc(b.label)}</span></span>
    </button>`;
  }).join("")}</div>`);
}

// Point at an agent in the bar or the list, and it stands out in both.
function highlight(key) {
  S.hl = key;
  const known = key && S.snap?.agents.some((a) => a.key === key);
  $("#usage .seg-bar")?.classList.toggle("focus", !!known);
  document.querySelectorAll("#usage .seg-part, #rows .agent").forEach((n) => n.classList.toggle("hl", !!known && n.dataset.key === key));
}

// ---------------------------------------------------------------- live: list
function filtered() {
  const q = $("#search").value.trim().toLowerCase();
  const list = S.snap.agents.filter((a) => {
    if (S.appFilter.size && !S.appFilter.has(a.app)) return false;
    if (S.state !== "all" && stateOf(a) !== S.state) return false;
    if (!q) return true;
    const hay = [a.appName, a.host, a.cwd, a.cmd, a.pid, a.plan?.title, a.rex?.sessionLabel, a.rex?.title, a.rex?.appMsg, ...a.components.map((c) => c.label)].join(" ").toLowerCase();
    return hay.includes(q);
  });
  const by = {
    mem: (a, b) => b.pssKb - a.pssKb,
    cpu: (a, b) => b.cpuPct - a.cpuPct,
    idle: (a, b) => idleMs(b) - idleMs(a),
    age: (a, b) => a.startedAt - b.startedAt,
    loc: (a, b) => where(a).localeCompare(where(b)),
  }[$("#sortBy").value];
  list.sort(by);
  // Hold the order while the pointer is on the list, so a row never slides
  // away from under a click.
  if (canHover.matches && $("#rows").matches(":hover")) {
    const pos = new Map(S.order.map((k, i) => [k, i]));
    list.sort((a, b) => (pos.get(a.key) ?? 1e9) - (pos.get(b.key) ?? 1e9));
  }
  S.order = list.map((a) => a.key);
  return list;
}

// One badge for status and auto-close: the small dial fills as the idle limit nears.
function statePill(a) {
  const st = stateOf(a), p = a.plan;
  if (st === "service") return `<span class="pill">Service</span>`;
  const why = p?.state === "blocked" && p.reason && p.reason !== "Working" ? `Won't auto-close: ${esc(p.reason)}` : "";
  if (st === "working") return `<span class="pill working"><i></i>Working</span>`;
  const idle = idleMs(a), dry = S.hib?.config.dryRun ? " (dry run)" : "";
  const base = st === "unknown" ? "No status" : idle ? `Idle ${dur(idle)}` : "Idle";
  if (p?.state === "kept") return `<span class="pill" ${tip("Kept alive. It won't be auto-closed.")}>📌 ${base}</span>`;
  if (p?.state === "eligible") return `<span class="pill soon" ${tip(`${base}<br>Closes at the next check${dry}`)}>Closing${dry}</span>`;
  if (p?.state === "waiting") {
    const left = p.closesAt - Date.now(), limit = (S.hib?.config.idleHours || 4) * 3600e3;
    const f = Math.min(1, Math.max(0, 1 - left / limit));
    const soon = left < 3600e3;
    return `<span class="pill ${soon ? "soon" : ""}" ${tip(`${base}<br>Auto-closes in ${dur(left)}${dry}`)}><span class="dial" style="--f:${(f * 100).toFixed(1)}%"></span>${soon ? `Closes in ${dur(left)}` : base}</span>`;
  }
  return `<span class="pill" ${why ? tip(why) : ""}>${base}</span>`;
}

function renderRows() {
  if (!S.snap) return;
  const list = filtered();
  const maxKb = Math.max(...S.snap.agents.map((a) => a.pssKb), 1);
  $("#empty").hidden = list.length > 0;
  morphList($("#rows"), list.map((a) => {
    const rank = { critical: 3, serious: 2, warning: 1 };
    // The idle badge already says an agent is idle; flag only what it doesn't.
    const worst = a.hints.filter((h) => rank[h.level] && !/^This agent has been \w+ for /.test(h.text)).sort((x, y) => rank[y.level] - rank[x.level])[0];
    const title = titleOf(a), h = a.history || [];
    const delta = h.length > 1 ? h[h.length - 1].mem - h[0].mem : 0;
    const sparkTip = h.length > 1 ? tip(`<b>${delta >= 0 ? "+" : "−"}${fmtKb(Math.abs(delta))}</b> in the last ${dur(h[h.length - 1].t - h[0].t)}<br>Between ${fmtKb(Math.min(...h.map((p) => p.mem)))} and ${fmtKb(Math.max(...h.map((p) => p.mem)))}`) : "";
    return `<article class="agent ${S.sel === a.key ? "sel" : ""}" data-key="${a.key}">
      ${avatar(a.app, stateOf(a))}
      <div class="who">
        <div class="name"><button class="title" data-act="open">${esc(title)}</button>${worst ? `<span class="flag ${worst.level}" ${tip(esc(worst.text))} aria-label="${esc(worst.text)}">${LVL_IC[worst.level]}</span>` : ""}</div>
        <div class="sub" title="${esc(shortPath(a.cwd))}">${esc(unique([a.appName !== title && a.appName, folder(a.cwd), where(a)]).join(" · "))}</div>
      </div>
      <div class="state">${statePill(a)}</div>
      <div class="sparkcell" ${sparkTip}>${sparkline(h, appColor(a.app))}</div>
      <div class="usecell">
        <div class="use"><b>${fmtKb(a.pssKb)}</b><span>${fmtPct(a.cpuPct)} CPU</span></div>
        <div class="bar"><span style="width:${((a.pssKb / maxKb) * 100).toFixed(1)}%;background:${appColor(a.app)}"></span></div>
      </div>
      <div class="acts">
        ${a.rex ? `<button class="btn small" data-act="jump" ${tip("Focus this block in Rex")}>Jump</button>` : ""}
        <button class="btn small danger" data-act="kill" ${tip("Stop this agent and its child processes")}>Stop</button>
      </div>
    </article>`;
  }).join(""));
  highlight(S.hl);
}

// ---------------------------------------------------------------- drawer
function openDrawer(key) {
  if (S.sel !== key) { S.detail = null; $("#dBody").scrollTop = 0; }
  S.sel = key;
  S.peek = S.peekKey === key ? S.peek : null;
  $("#drawer").hidden = $("#scrim").hidden = false;
  history.replaceState(null, "", `#agent=${key}`);
  const a = agentByKey(key);
  if (a) drawerTitle(a);
  if (!S.detail) $("#dBody").innerHTML = `<div class="skel" style="height:80px"></div><div class="skel" style="height:220px"></div>`;
  renderRows();
  loadDetail();
}
function closeDrawer() {
  S.sel = null;
  S.detail = null;
  $("#drawer").hidden = $("#scrim").hidden = true;
  hideTip();
  history.replaceState(null, "", S.tab === "live" ? location.pathname : `#${S.tab}`);
  renderRows();
}

function breakdown(a) {
  // Agent process + top components; the rest folds into "Other". Colors are assigned
  // by component pid order (stable while components live), not by size rank.
  const top = a.components.filter((c) => c.pssKb > 0).slice(0, 6);
  const shown = new Set(top.map((c) => c.pid));
  const rest = a.components.filter((c) => !shown.has(c.pid)).reduce((s, c) => s + c.pssKb, 0);
  // The agent itself wears its app color; components take the remaining slots in order.
  const selfSlot = APP_SLOT[a.app] ?? 8;
  const slots = [1, 2, 3, 4, 5, 6, 7, 8].filter((n) => n !== selfSlot);
  const byPid = [...top].sort((x, y) => x.pid - y.pid);
  const color = new Map(byPid.map((c, i) => [c.pid, `var(--s${slots[i]})`]));
  const segs = [{ label: `${a.appName} itself`, kb: a.self.pssKb, color: appColor(a.app) }, ...top.map((c) => ({ label: c.label, kb: c.pssKb, color: color.get(c.pid) }))];
  if (rest > 0) segs.push({ label: "Other children", kb: rest, color: "var(--other)" });
  return { segs, color };
}

function drawerTitle(a) {
  const title = titleOf(a);
  morph($("#dTitle"), `${avatar(a.app, stateOf(a))}<div><h2>${esc(title)}</h2><div class="sub">${esc(unique([a.appName !== title && a.appName, where(a)]).join(" · "))}</div></div>${statePill(a)}`);
}

function renderDrawer() {
  const a = S.detail;
  if (!a) return;
  drawerTitle(a);
  const { segs, color } = breakdown(a);
  const total = segs.reduce((s, x) => s + x.kb, 0) || 1;
  const g = a.growthKbPerMin;
  const body = $("#dBody");
  const hist = a.history || [];
  const canSave = !!a.plan?.sessionId;

  morph(body, `
    <div class="action-row">
      ${a.rex ? `<button class="btn primary" data-dact="jump">Jump to block</button><button class="btn" data-dact="peek">${S.peek ? "Refresh terminal" : "Show terminal"}</button>` : ""}
      ${canSave ? `<button class="btn" data-dact="hibernate" ${tip("Save to History and close. Reopen it any time.")}>Hibernate</button>
      <button class="btn" data-dact="keep">${a.plan.state === "kept" ? "Allow auto-close" : "Keep alive"}</button>` : ""}
      <details class="menu"><summary class="btn danger">Stop…</summary><div class="menu-pop">
        <button data-dact="term">Stop agent<small>Asks it to exit (SIGTERM)</small></button>
        <button data-dact="kill">Force kill<small>Ends it immediately (SIGKILL)</small></button>
        ${a.rex ? `<button data-dact="close">Close Rex block<small>Also closes its shell</small></button>` : ""}
      </div></details>
    </div>
    ${S.peek && S.peekKey === a.key ? `<pre class="peek">${esc(S.peek)}</pre>` : ""}

    <div class="kpis">
      <div><b>${fmtKb(a.pssKb)}</b><span>memory</span></div>
      <div><b>${fmtPct(a.cpuPct)}</b><span>CPU</span></div>
      <div><b>${g === null ? "…" : Math.abs(g) < 1024 ? "Steady" : `${g >= 0 ? "+" : "−"}${fmtKb(Math.abs(g))}`}</b><span>${g === null || Math.abs(g) < 1024 ? "memory trend" : "per minute"}</span></div>
      <div><b>${dur(Date.now() - a.startedAt)}</b><span>running</span></div>
    </div>
    ${trend(hist, "mem", body.clientWidth - (narrowScreen() ? 32 : 48), 150)}
    ${a.hints.length ? `<div class="insights">${a.hints.map((h) => `<div class="insight lvl-${h.level}"><span class="ic" aria-hidden="true">${LVL_IC[h.level]}</span><span>${esc(h.text)}</span></div>`).join("")}</div>` : ""}

    <h3>What's using the memory</h3>
    <div class="seg-bar slim">${segs.map((s, i) => `<span class="seg-part" data-key="s${i}" style="flex-grow:${((s.kb / total) * 1000).toFixed(2)};background:${s.color}" ${tip(`<b>${esc(s.label)}</b><br>${fmtKb(s.kb)} · ${Math.round((s.kb / total) * 100)}%`)}></span>`).join("")}</div>
    <div class="table-wrap"><table class="comp">
      <thead><tr><th>Component</th><th class="num">Memory</th><th class="num">CPU</th><th class="num">Processes</th><th></th></tr></thead>
      <tbody>
        <tr data-key="self"><td>${swatch(appColor(a.app))}${esc(a.appName)} itself</td><td class="num">${fmtKb(a.self.pssKb)}</td><td class="num">${fmtPct(a.self.cpuPct)}</td><td class="num">1</td><td></td></tr>
        ${a.components.map((c) => `<tr data-key="${c.pid}:${c.startTicks}"><td title="${esc(c.label)}">${swatch(color.get(c.pid) ?? "var(--other)")}${esc(c.label)} <span class="cat">${esc(c.category)}${c.hasBrowser ? ", browser" : ""}</span></td>
          <td class="num">${fmtKb(c.pssKb)}</td><td class="num">${fmtPct(c.cpuPct)}</td><td class="num">${c.procCount}</td>
          <td class="num"><button class="btn small danger" data-kill-comp="${c.pid}:${c.startTicks}" data-label="${esc(c.label)}" data-n="${c.procCount}" data-kb="${c.pssKb}">Kill</button></td></tr>`).join("")}
      </tbody>
    </table></div>

    <details class="fold"><summary>Details</summary><div class="kv">
      <div>Process</div><div class="mono">${a.pid}</div>
      <div>Folder</div><div class="mono">${esc(a.cwd)}</div>
      <div>Command</div><div class="mono">${esc(a.cmd)}</div>
      <div>Started</div><div>${esc(new Date(a.startedAt).toLocaleString())}</div>
      <div>Status</div><div>${esc(unique([a.rex?.appState ?? "Not reported", a.rex?.appMsg]).join(" · "))}</div>
      <div>Session</div><div class="mono">${esc(a.plan?.sessionId ?? "Unknown")}</div>
      <div>Auto-close</div><div>${a.plan?.state === "waiting" ? `In ${dur(a.plan.closesAt - Date.now())}` : esc(a.plan?.reason ?? "Unknown")}</div>
      <div>Heap</div><div>${fmtKb(a.self.anonKb)} in the agent process</div>
      <div>RSS, swap</div><div>${fmtKb(a.rssKb)} RSS (counts shared pages more than once), ${fmtKb(a.swapKb)} swapped</div>
      <div>Threads</div><div>${a.threads}${a.fds >= 0 ? `, ${a.fds} open files` : ""}</div>
      ${a.rex ? `<div>Rex block</div><div class="mono">${esc(a.rex.blockId)}</div>` : `<div>Parent</div><div>${esc(a.parentDesc)}</div>`}
    </div></details>

    <details class="fold"><summary>Process tree <span class="count">${a.tree.length}</span></summary>
    <div class="table-wrap"><table class="tree">
      <thead><tr><th>Process</th><th class="num">Memory</th><th class="num">Heap</th><th class="num">CPU</th><th class="num">PID</th></tr></thead>
      <tbody>${a.tree.map((r) => `<tr data-key="p${r.pid}" title="${esc(r.cmd)}"><td class="cmd" style="padding-left:${8 + r.depth * 14}px">${r.depth ? "└ " : ""}<b>${esc(r.name)}</b> <span class="muted">${esc(r.cmd.slice(0, 140))}</span></td>
          <td class="num" data-label="Memory">${fmtKb(r.pssKb)}</td><td class="num" data-label="Heap">${fmtKb(r.anonKb)}</td><td class="num" data-label="CPU">${fmtPct(r.cpuPct)}</td><td class="num muted" data-label="PID">${r.pid}</td></tr>`).join("")}</tbody>
    </table></div></details>`);
  bindTrend(body, hist, "mem");
}

// ---------------------------------------------------------------- actions
function confirmBox(title, html, okLabel = "Confirm") {
  return new Promise((resolve) => {
    $("#mTitle").textContent = title;
    $("#mText").innerHTML = html;
    $("#mOk").textContent = okLabel;
    $("#modal").hidden = false;
    const back = document.activeElement;
    $("#mCancel").focus();
    const done = (v) => { $("#modal").hidden = true; $("#mOk").onclick = $("#mCancel").onclick = null; back?.focus?.(); resolve(v); };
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
     ${isService(a) ? "" : `<p>It's saved to <b>History</b> first, so you can reopen the conversation later.</p>`}
     ${a.rex?.appState === "working" ? `<p class="flag critical">⛔ This agent is working right now.</p>` : ""}
     ${isService(a) ? `<p class="flag serious">▲ This also stops every agent ${esc(a.appName)} is running. If it runs as a systemd service, it may start again by itself.</p>` : ""}
     ${a.rex ? `<p class="muted">The Rex block stays open and returns to its shell.</p>` : ""}`,
    signal === "KILL" ? "Force kill" : "Stop agent",
  );
  if (!ok) return;
  try {
    const r = await post("/api/kill", { pid: a.pid, startTicks: a.startTicks, signal });
    toast(isService(a) ? `Sent ${r.signal} to ${r.results.filter((x) => x.ok).length} processes` : "Stopped. It's in History now.");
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
    `<p>This closes the Rex terminal block <b>${esc(where(a))}</b> (${esc(a.rex.title || a.rex.blockLabel)}), and with it the shell and everything running in it, including <b>${esc(a.appName)}</b>.</p>
     <p>The agent is saved to <b>History</b> first, so you can reopen the conversation later.</p>`,
    "Close block",
  );
  if (!ok) return;
  try { await post("/api/rex/close", { key: a.key }); toast("Block closed. The agent is in History now."); closeDrawer(); } catch (e) { toast(`Failed: ${e.message}`); }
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
  } catch (e) { toast(`Failed: ${e.message}`); }
  renderHib(); // on failure this puts the control back
}

const STEPS = [0.25, 0.5, 1, 2, 3, 4, 6, 8, 12, 24, 48, 72, 168];

function renderHib() {
  const h = S.hib;
  if (!h) return;
  $("#histCount").textContent = h.history.filter((e) => e.status === "hibernated" && !isHostedExit(e)).length || "";
  if (S.tab === "history") renderHistory();
  if (S.tab !== "live") return;
  const c = h.config, agents = S.snap?.agents ?? [];
  const waiting = agents.filter((a) => a.plan?.state === "waiting").sort((x, y) => x.plan.closesAt - y.plan.closesAt);
  const due = agents.filter((a) => a.plan?.state === "eligible");
  const next = due[0] ?? waiting[0];
  const when = due.length ? (c.dryRun ? "due now" : "closing now") : next ? `in ${dur(next.plan.closesAt - Date.now())}` : "";
  morph($("#hibBar"), `
    <label class="switch strong"><input type="checkbox" id="cfgEnabled" ${c.enabled ? "checked" : ""}/><i></i>Auto-close idle agents</label>
    <div class="stepper ${c.enabled ? "" : "off"}">after
      <span><button data-step="-1" aria-label="Fewer hours">−</button><input type="number" id="cfgHours" min="0.25" max="168" step="any" value="${c.idleHours}" aria-label="Hours idle before closing"/><button data-step="1" aria-label="More hours">+</button></span>hours</div>
    <details class="menu"><summary class="btn small ghost">Options</summary><div class="menu-pop up">
      <label class="switch"><input type="checkbox" id="cfgBlock" ${c.closeBlock ? "checked" : ""}/><i></i><span>Close the Rex block too<small>Only if nothing else runs in it</small></span></label>
      <label class="switch"><input type="checkbox" id="cfgDry" ${c.dryRun ? "checked" : ""}/><i></i><span>Dry run<small>Log what would close, close nothing</small></span></label>
    </div></details>
    ${c.enabled && c.dryRun ? `<span class="pill soon">Dry run</span>` : ""}
    <span class="next">${!c.enabled ? "" : next ? `Next: <button class="link" data-open="${next.key}">${esc(titleOf(next))}</button> <span>${when}</span>` : "Nothing waiting to close"}</span>`);
}

// ---------------------------------------------------------------- history
// Runs T3 Code started and ended by itself. They pile up quickly and nobody closed them.
const isHostedExit = (e) => e.trigger === "exit" && !!e.host;

function renderHistory() {
  const h = S.hib;
  if (!h) return;
  const all = h.history || [], hosted = all.filter(isHostedExit).length;
  $("#hHostedWrap").hidden = !hosted;
  const closed = $("#hShowHosted").checked ? all : all.filter((e) => !isHostedExit(e));
  // Only memory someone chose to free counts, not agents that exited on their own.
  const freedBy = closed.filter((e) => e.trigger !== "exit");
  const freed = freedBy.reduce((s, e) => s + (e.memKb || 0), 0);
  const apps = new Map();
  for (const e of closed) {
    const x = apps.get(e.app) || { app: e.app, name: e.appName, kb: 0, n: 0 };
    if (e.trigger !== "exit") x.kb += e.memKb || 0;
    x.n++;
    apps.set(e.app, x);
  }
  if (S.hApp && !apps.has(S.hApp)) S.hApp = null;
  const byApp = [...apps.values()].sort((a, b) => b.kb - a.kb);
  $("#historySummary").hidden = !closed.length;
  morph($("#historySummary"), `
    <div class="big"><strong>${fmtKb(freed)}</strong><span>freed by closing ${freedBy.length} agent${freedBy.length === 1 ? "" : "s"}</span></div>
    <div class="seg-bar slim ${S.hApp ? "focus" : ""}">${byApp.filter((x) => x.kb).map((x) => `<button class="seg-part ${S.hApp === x.app ? "hl" : ""}" data-key="${esc(x.app)}" style="flex-grow:${((x.kb / (freed || 1)) * 1000).toFixed(2)};background:${appColor(x.app)}" aria-label="${esc(x.name)}" ${tip(`<b>${esc(x.name)}</b><br>${fmtKb(x.kb)} freed`)}></button>`).join("")}</div>
    <div class="chips">${byApp.map((x) => `<button class="chip ${S.hApp === x.app ? "on" : ""}" data-key="${esc(x.app)}" aria-pressed="${S.hApp === x.app}">${badge(x.app)}${esc(x.name)} <span class="count">${x.n}</span></button>`).join("")}</div>`);

  const q = $("#hSearch").value.trim().toLowerCase();
  const showResumed = $("#hShowResumed").checked;
  const whereClosed = (e) => e.whereLabel || (e.rexSessionLabel ? `${e.rexSessionLabel} › W${e.rexWindowIndex}` : e.host || "");
  const list = closed.filter((e) => (showResumed || e.status === "hibernated") && (!S.hApp || e.app === S.hApp) && (!q || `${e.title} ${e.cwd} ${e.appName} ${e.rexSessionLabel} ${e.whereLabel || ""} ${e.rexBlockTitle || ""} ${e.sessionId}`.toLowerCase().includes(q)));
  $("#hEmpty").hidden = list.length > 0;
  $("#hEmpty").textContent = closed.length ? "Nothing in History matches." : "Nothing here yet. Agents that stop or get closed show up here, ready to reopen.";
  $("#hDb").textContent = h.dbPath ? `Saved on this computer in ${h.dbPath}` : "";
  let lastDay = "";
  morph($("#historyList"), list.map((e) => {
    const d = new Date(e.hibernatedAt), day = d.toDateString();
    const header = day !== lastDay ? `<h3 class="day" data-key="day-${day}">${day === new Date().toDateString() ? "Today" : esc(d.toLocaleDateString([], { weekday: "long", month: "long", day: "numeric" }))}</h3>` : "";
    lastDay = day;
    const resumed = e.status === "resumed", open = S.hOpen.has(e.id);
    const canResume = Array.isArray(e.resumeCmd) && e.resumeCmd.length > 0;
    const how = { auto: "Auto-closed", manual: "Hibernated", stop: "Stopped", kill: "Force-killed", block: "Closed with its Rex block", exit: "Exited" }[e.trigger] || "Closed";
    const facts = !open ? "" : `<div class="kv">
      ${[["Folder", shortPath(e.cwd)], ["Ran for", e.startedAt && dur(e.hibernatedAt - e.startedAt)], ["Idle for", e.lastActiveAt && dur(e.hibernatedAt - e.lastActiveAt)], ["Reopened", resumed && e.resumedAt && new Date(e.resumedAt).toLocaleString()], ["Rex block", e.blockClosed && "Closed"], ["Process", e.pid], ["Command", canResume && e.resumeCmd.join(" ")]].filter((x) => x[1]).map(([k, v]) => `<div>${k}</div><div>${esc(v)}</div>`).join("")}</div>
      <div class="action-row">${canResume ? `<button class="btn small" data-h="copy">Copy command</button>` : ""}<button class="btn small ghost" data-h="remove">Remove from History</button></div>`;
    return `${header}<article class="hcard ${resumed ? "resumed" : ""} ${open ? "open" : ""}" data-key="${esc(e.id)}">
      ${avatar(e.app)}
      <div class="who"><div class="name"><button class="title" data-h="toggle" aria-expanded="${open}">${esc(e.title)}</button></div>
        <div class="sub">${esc(unique([e.appName !== e.title && e.appName, folder(e.cwd), whereClosed(e)]).join(" · "))}</div></div>
      <div class="hmeta"><b>${fmtKb(e.memKb || 0)}</b><span>${resumed ? "Reopened" : how} ${esc(clock(resumed && e.resumedAt ? e.resumedAt : e.hibernatedAt))}</span></div>
      <div class="hbtn">${canResume ? `<button class="btn small ${resumed ? "ghost" : ""}" data-h="resume">${resumed ? "Open again" : "Resume"}</button>` : ""}</div>
      ${open ? `<div class="hfacts">${facts}</div>` : ""}
    </article>`;
  }).join(""));
  morph($("#hibLog"), h.log.length ? h.log.map((l) => `<div><time>${esc(new Date(l.at).toLocaleString([], { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" }))}</time>${esc(l.text)}</div>`).join("") : `<div>No activity yet.</div>`);
}

// ---------------------------------------------------------------- tokens
const cacheOf = (u) => (u.cacheRead || 0) + (u.cacheWrite || 0);
const TOK_PARTS = [
  { key: "input", label: "Input", get: (u) => u.input || 0, color: "var(--s1)" },
  { key: "output", label: "Output", get: (u) => u.output || 0, color: "var(--s2)" },
  { key: "cache", label: "Cache", get: cacheOf, color: "var(--s3)" },
];

function renderTokens() {
  const t = S.tokens;
  if (!t || S.tab !== "tokens") return;
  const plans = t.plans || [];
  const metered = plans.filter((p) => p.bars?.length), bare = plans.filter((p) => !p.bars?.length);
  morph($("#planLimits"), metered.map((p) => `<article class="card plan-card" data-key="${esc(p.app)}" ${p.fetchedAt ? `title="Checked ${esc(new Date(p.fetchedAt).toLocaleTimeString())}"` : ""}>
      <header>${avatar(p.app)}<h2>${esc(p.appName)}</h2>${p.plan && p.plan !== p.appName ? `<span class="muted">${esc(p.plan)}</span>` : ""}</header>
      ${p.bars.map((b) => {
        const r = refill(b.resetsAt), tone = toneOf(b);
        return `<div class="limit-line ${tone}" ${r ? tip(`Refills ${esc(r.at)}`) : ""}>
          <div><span>${tone ? `${LVL_IC[tone]} ` : ""}${esc(b.label)}</span><b>${leftOf(b) <= 0 ? "Limit reached" : `${leftText(b)} left`}</b></div>
          <div class="meter"><span style="width:${leftOf(b).toFixed(1)}%"></span></div>
          ${r ? `<small>${r.text}</small>` : ""}
        </div>`;
      }).join("")}
      ${p.note ? `<small>${esc(p.note)}</small>` : ""}
    </article>`).join("") + (bare.length ? `<div class="bare" data-key="no-meter">${bare.map((p) => `<div class="bare-line">${avatar(p.app)}<div><b>${esc(p.appName)}</b><small ${p.note ? tip(esc(p.note)) : ""}>${esc(p.detail || p.note || p.plan)}</small></div></div>`).join("")}</div>` : ""));

  const rows = (t.agents || []).filter((a) => a.tokens), silent = (t.agents || []).filter((a) => !a.tokens);
  const val = { input: (u) => u.input, output: (u) => u.output, cache: cacheOf, total: (u) => u.total, cost: (u) => u.cost || 0 };
  rows.sort((a, b) => val[S.tokSort](b.tokens) - val[S.tokSort](a.tokens));
  const max = Math.max(...rows.map((a) => a.tokens.total), 1);
  const cost = rows.some((a) => a.tokens.cost > 0);
  const th = (k, label, color) => `<th class="num" aria-sort="${S.tokSort === k ? "descending" : "none"}"><button data-sort="${k}" class="${S.tokSort === k ? "on" : ""}">${color ? swatch(color) : ""}${label}</button></th>`;
  morph($("#tokenTable"), `<div class="section-head"><h2>Tokens by running agent</h2></div>
    ${rows.length ? `<div class="table-wrap"><table class="tokens">
      <thead><tr><th>Agent</th><th class="mixcol"></th>${TOK_PARTS.map((p) => th(p.key, p.label, p.color)).join("")}${th("total", "Total")}${cost ? th("cost", "Cost") : ""}</tr></thead>
      <tbody>${rows.map((a) => {
        const u = a.tokens;
        const info = TOK_PARTS.map((p) => `${p.label}: <b>${p.get(u).toLocaleString()}</b> (${Math.round((p.get(u) / (u.total || 1)) * 100)}%)`).join("<br>");
        return `<tr data-key="${a.key}">
          <td><div class="cell">${avatar(a.app)}<div class="who"><div class="name"><button class="title">${esc(a.title)}</button></div><div class="sub">${esc(unique([a.appName !== a.title && a.appName, u.model]).join(" · "))}</div></div></div></td>
          <td class="mixcol" ${tip(info)}><div class="mix" style="width:${Math.max(3, (u.total / max) * 100).toFixed(1)}%">${TOK_PARTS.map((p) => `<span style="flex-grow:${((p.get(u) / (u.total || 1)) * 1000).toFixed(2)};background:${p.color}"></span>`).join("")}</div></td>
          ${TOK_PARTS.map((p) => `<td class="num" data-label="${p.label}">${fmtTok(p.get(u))}</td>`).join("")}
          <td class="num" data-label="Total"><b>${fmtTok(u.total)}</b></td>
          ${cost ? `<td class="num" data-label="Cost">${u.cost == null ? "—" : `$${Number(u.cost).toFixed(2)}`}</td>` : ""}
        </tr>`;
      }).join("")}</tbody></table></div>` : `<p class="empty">No running agent has a token record yet.</p>`}
    ${silent.length ? `<p class="silent">No token record: ${silent.map((a) => `<button class="chip" data-key="${a.key}" ${tip(esc(a.note || "No token record"))}>${badge(a.app)}${esc(a.title)}</button>`).join(" ")}</p>` : ""}`);
}

$("#tokenTable").addEventListener("click", (e) => {
  const sort = e.target.closest("[data-sort]");
  if (sort) { S.tokSort = sort.dataset.sort; return renderTokens(); }
  const row = e.target.closest("[data-key]");
  if (row && agentByKey(row.dataset.key)) openDrawer(row.dataset.key);
});

$("#historySummary").addEventListener("click", (e) => {
  const app = e.target.closest("[data-key]")?.dataset.key;
  if (!app) return;
  S.hApp = S.hApp === app ? null : app;
  renderHistory();
});

$("#historyList").addEventListener("click", async (ev) => {
  const card = ev.target.closest(".hcard");
  if (!card) return;
  const id = card.dataset.key;
  const btn = ev.target.closest("[data-h]");
  const act = btn?.dataset.h ?? (ev.target.closest(".hfacts") ? null : "toggle");
  const e = S.hib.history.find((x) => x.id === id);
  if (!e || !act) return;
  if (act === "toggle") {
    S.hOpen.has(id) ? S.hOpen.delete(id) : S.hOpen.add(id);
    renderHistory();
  } else if (act === "resume") {
    btn.disabled = true;
    btn.textContent = "Opening…";
    try {
      await post("/api/hibernate/resume", { id });
      toast(`Reopened “${e.title}” in a new Rex window`);
      S.hib = await getJson("/api/hibernate");
      renderHib();
    } catch (err) {
      toast(`Couldn't resume: ${err.message}`);
      renderHistory();
    }
  } else if (act === "copy") {
    const cmd = `cd ${JSON.stringify(e.cwd)} && ${e.resumeCmd.join(" ")}`;
    try {
      await navigator.clipboard.writeText(cmd);
      toast("Command copied");
    } catch (_) { toast(`Couldn't copy. The command is: ${cmd}`); }
  } else if (act === "remove") {
    const again = e.resumeCmd?.length ? `, so you can still open it with <code>${esc(e.resumeCmd.join(" "))}</code>` : "";
    if (!(await confirmBox("Remove from History?", `<p>“${esc(e.title)}” is removed from this list. The conversation itself isn't deleted${again}.</p>`, "Remove"))) return;
    try {
      await post("/api/hibernate/remove", { id });
      S.hib.history = S.hib.history.filter((x) => x.id !== id);
      renderHib();
    } catch (err) { toast(`Failed: ${err.message}`); }
  }
});

const saveHours = (v) => (v >= 0.25 && v <= 168 ? setCfg({ idleHours: v }) : toast("Enter between 0.25 and 168 hours"));
$("#hibBar").addEventListener("change", (e) => {
  const id = e.target.id;
  if (id === "cfgEnabled") setCfg({ enabled: e.target.checked });
  if (id === "cfgDry") setCfg({ dryRun: e.target.checked });
  if (id === "cfgBlock") setCfg({ closeBlock: e.target.checked });
  if (id === "cfgHours") saveHours(parseFloat(e.target.value));
});
$("#hibBar").addEventListener("click", (e) => {
  const open = e.target.closest("[data-open]");
  if (open) return openDrawer(open.dataset.open);
  const step = +e.target.closest("[data-step]")?.dataset.step;
  if (!step) return;
  const now = S.hib.config.idleHours;
  const v = step > 0 ? STEPS.find((x) => x > now) : STEPS.findLast((x) => x < now);
  if (v) saveHours(v);
});

// ---------------------------------------------------------------- tabs
function showTab(tab) {
  S.tab = tab;
  document.querySelectorAll(".tabs button").forEach((x) => {
    x.classList.toggle("on", x.dataset.tab === tab);
    x.dataset.tab === tab ? x.setAttribute("aria-current", "page") : x.removeAttribute("aria-current");
  });
  for (const t of ["live", "tokens", "history"]) $(`#tab-${t}`).hidden = t !== tab;
  history.replaceState(null, "", tab === "live" ? location.pathname : `#${tab}`);
  hideTip();
  if (S.snap) render();
  renderHib();
  renderTokens();
}
$(".tabs").addEventListener("click", (e) => {
  const b = e.target.closest("button[data-tab]");
  if (b) showTab(b.dataset.tab);
});
["#hSearch", "#hShowResumed", "#hShowHosted"].forEach((x) => $(x).addEventListener("input", renderHistory));

// ---------------------------------------------------------------- tooltip
function showTip(e, html) {
  const t = $("#tooltip");
  if (t.innerHTML !== html) t.innerHTML = html;
  t.hidden = false;
  const x = Math.min(e.clientX + 14, window.innerWidth - t.offsetWidth - 8);
  const y = e.clientY + 18 + t.offsetHeight > window.innerHeight ? e.clientY - t.offsetHeight - 12 : e.clientY + 18;
  t.style.left = `${Math.max(8, x)}px`;
  t.style.top = `${Math.max(8, y)}px`;
}
const hideTip = () => ($("#tooltip").hidden = true);
document.addEventListener("pointermove", (e) => {
  if (e.pointerType === "touch" || e.target.closest?.(".trend")) return;
  const el = e.target.closest?.("[data-tip]");
  el ? showTip(e, el.dataset.tip) : hideTip();
});
document.addEventListener("focusin", (e) => {
  const el = e.target.matches(":focus-visible") && e.target.closest("[data-tip]");
  if (!el) return hideTip();
  const r = el.getBoundingClientRect();
  showTip({ clientX: r.left, clientY: r.bottom - 10 }, el.dataset.tip);
});
document.documentElement.addEventListener("pointerleave", hideTip);

// ---------------------------------------------------------------- events
$("#usage").addEventListener("click", (e) => {
  const metric = e.target.closest("[data-metric]")?.dataset.metric;
  if (metric) { S.metric = metric; return renderUsage(); }
  const key = e.target.closest("button.seg-part")?.dataset.key;
  if (key) openDrawer(key);
});
for (const id of ["#usage", "#rows"]) {
  $(id).addEventListener("pointerover", (e) => {
    if (e.pointerType === "touch") return;
    const key = e.target.closest(".seg-part, .agent")?.dataset.key ?? null;
    if (key !== S.hl) highlight(key);
  });
  $(id).addEventListener("pointerleave", () => highlight(null));
}
$("#limits").addEventListener("click", (e) => {
  const app = e.target.closest(".limit")?.dataset.key;
  if (!app) return;
  showTab("tokens");
  const card = document.querySelector(`.plan-card[data-key="${CSS.escape(app)}"]`);
  card?.scrollIntoView({ block: "nearest" });
  if (!calm.matches) card?.animate([{ borderColor: "var(--accent)" }, { borderColor: "transparent" }], 1400);
});
$("#rows").addEventListener("click", (e) => {
  const card = e.target.closest(".agent");
  if (!card) return;
  const a = agentByKey(card.dataset.key);
  const act = e.target.closest("[data-act]")?.dataset.act;
  if (act === "kill") return stopAgent(a);
  if (act === "jump") return jump(a);
  openDrawer(card.dataset.key);
});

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
  const app = e.target.closest(".chip")?.dataset.key;
  if (!app) return;
  S.appFilter.has(app) ? S.appFilter.delete(app) : S.appFilter.add(app);
  render();
});
$("#stateFilters").addEventListener("click", (e) => {
  const st = e.target.closest("[data-state]")?.dataset.state;
  if (!st) return;
  S.state = st;
  render();
});
$("#insights").addEventListener("click", (e) => {
  if (!e.target.closest("[data-show-idle]")) return;
  S.state = "idle";
  $("#sortBy").value = "idle";
  render();
  $(".toolbar").scrollIntoView({ block: "nearest", behavior: calm.matches ? "auto" : "smooth" });
});
$("#clearFilters").onclick = () => {
  S.appFilter.clear();
  S.state = "all";
  $("#search").value = "";
  render();
};
["#search", "#sortBy"].forEach((s) => $(s).addEventListener("input", renderRows));
$("#dClose").onclick = $("#scrim").onclick = closeDrawer;
$("#pauseBtn").onclick = () => {
  S.paused = !S.paused;
  setLive("live");
};
// Theme button: System -> Light -> Dark. System means no data-theme, so CSS follows the desktop.
const THEMES = ["system", "light", "dark"];
const themeNow = () => document.documentElement.dataset.theme || "system";
function setTheme(theme) {
  if (theme === "system") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
  const label = `Theme: ${theme}`;
  $("#themeBtn").title = label;
  $("#themeBtn").setAttribute("aria-label", label);
}
setTheme(themeNow());
$("#themeBtn").onclick = () => {
  const theme = THEMES[(THEMES.indexOf(themeNow()) + 1) % THEMES.length];
  setTheme(theme);
  try { localStorage.setItem("theme", theme); } catch { /* storage blocked: lasts until reload */ }
};
// Menus close when you click elsewhere or pick an action.
document.addEventListener("click", (e) => {
  for (const m of document.querySelectorAll("details.menu[open]")) if (!m.contains(e.target) || e.target.closest("[data-dact]")) m.open = false;
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    const menu = $("details.menu[open]");
    if (!$("#modal").hidden) $("#mCancel").click();
    else if (menu) menu.open = false;
    else if (S.sel) closeDrawer();
    return;
  }
  if (e.ctrlKey || e.metaKey || e.altKey || !$("#modal").hidden || e.target.closest("input, select, textarea")) return;
  if (e.key === "/") {
    const box = S.tab === "history" ? $("#hSearch") : S.tab === "live" ? $("#search") : null;
    if (box) { e.preventDefault(); if (S.sel) closeDrawer(); box.focus(); }
  } else if (S.sel && S.tab === "live" && (e.key === "j" || e.key === "k")) {
    // Step through the list without closing the panel.
    const next = S.order[S.order.indexOf(S.sel) + (e.key === "j" ? 1 : -1)];
    if (next) openDrawer(next);
  }
});

if (location.hash === "#history" || location.hash === "#tokens") showTab(location.hash.slice(1));
poll();
// A link from Rex may reuse an open tab with a new hash: follow it.
addEventListener("hashchange", () => {
  if (/^#(agent|block)=/.test(location.hash)) {
    S.sel = null;
    poll.didHash = false;
  }
});
addEventListener("resize", () => {
  if (S.snap) render();
  if (S.detail) renderDrawer();
});
