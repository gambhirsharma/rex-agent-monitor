// Rex Agent Monitor - local dashboard for AI agents running on this machine / in Rex.
mod agents;
mod hibernate;
mod listen;
mod procs;
mod rex;
mod tokens;
mod util;

use agents::{global_insights, Agent, Builder};
use hibernate as hib;
use procs::{count_fds, scan_all, system_mem, CpuSampler, ProcTable};
use rex::RexSnapshot;
use serde_json::{json, Map, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};
use listen::{bind_http, covers_all_interfaces, extra_hosts, host_allowed, http_url, listen_mode, requested_host, requested_port, tailscale_addrs, unique_hosts, ListenMode};
use util::{now_ms, parse_iso_ms, url_decode};

const SAMPLE_MS: u64 = 2000;
const REX_MS: u64 = 4000;

// ------------------------------------------------------------------ state

/// What the HTTP handlers read: one consistent process table + agent list.
#[derive(Default)]
struct Snap {
    procs: ProcTable,
    agents: Vec<Agent>,
}

struct Sampler {
    cpu: CpuSampler,
    builder: Builder,
    last_sample_ms: f64,
}

struct App {
    sampler: Mutex<Sampler>, // also serializes samples
    snap: RwLock<Arc<Snap>>,
    rex: RwLock<Arc<RexSnapshot>>,
    rex_busy: AtomicBool,
    last_sample_ms: Mutex<f64>,
}

fn app() -> &'static App {
    static A: OnceLock<App> = OnceLock::new();
    A.get_or_init(|| App {
        sampler: Mutex::new(Sampler { cpu: CpuSampler::default(), builder: Builder::default(), last_sample_ms: 0.0 }),
        snap: RwLock::new(Arc::new(Snap::default())),
        rex: RwLock::new(Arc::new(RexSnapshot { ok: false, error: Some("loading".into()), blocks: vec![], at: 0.0 })),
        rex_busy: AtomicBool::new(false),
        last_sample_ms: Mutex::new(0.0),
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn snap() -> Arc<Snap> {
    app().snap.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn rex_snap() -> Arc<RexSnapshot> {
    app().rex.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn sample() {
    let a = app();
    let mut s = lock(&a.sampler);
    let t0 = Instant::now();
    let mut next = scan_all();
    s.cpu.apply(&mut next);
    let blocks = rex_snap();
    let agents = s.builder.build_agents(&next, &blocks.blocks);
    let observed = agents.clone();
    *a.snap.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(Snap { procs: next, agents });
    s.last_sample_ms = s.last_sample_ms * 0.8 + t0.elapsed().as_secs_f64() * 1000.0 * 0.2; // smoothed
    *lock(&a.last_sample_ms) = s.last_sample_ms;
    drop(s);
    // Record agents that vanished since the last sample (Stop, cancel, Ctrl-C, /exit).
    hib::observe_agents(&observed);
}

fn refresh_rex() {
    let a = app();
    if a.rex_busy.swap(true, Ordering::SeqCst) {
        return;
    }
    // Blocks holding an agent get their status refreshed every round.
    let hot: std::collections::HashSet<String> =
        snap().agents.iter().filter_map(|x| x.rex.as_ref().map(|r| r.block.block_id.clone())).collect();
    let s = rex::snapshot(&hot);
    *a.rex.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(s);
    a.rex_busy.store(false, Ordering::SeqCst);
}

fn later(ms: u64, f: impl FnOnce() + Send + 'static) {
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(ms));
        f();
    });
}

fn every(ms: u64, f: impl Fn() + Send + 'static) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(ms));
        f();
    });
}

// ------------------------------------------------------------------ helpers

fn summary(a: &Agent, full_history: bool) -> Map<String, Value> {
    let mut v = match serde_json::to_value(a) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    v.remove("treePids");
    if !full_history {
        let h = &a.history[a.history.len().saturating_sub(90)..];
        v.insert("history".into(), json!(h));
    }
    v.insert("plan".into(), json!(hib::plan(a)));
    v
}

/// Find a pid inside a known agent tree. Kills are only allowed for these.
fn locate(s: &Snap, pid: i32, start_ticks: u64) -> Option<(Agent, bool)> {
    let p = s.procs.get(&pid)?;
    if p.start_ticks != start_ticks {
        return None; // gone or pid was reused
    }
    s.agents.iter().find(|a| a.tree_pids.contains(&pid)).map(|a| (a.clone(), a.pid == pid))
}

fn descendants(procs: &ProcTable, pid: i32) -> Vec<i32> {
    let mut kids: std::collections::HashMap<i32, Vec<i32>> = Default::default();
    for p in procs.values() {
        kids.entry(p.ppid).or_default().push(p.pid);
    }
    let mut out = vec![];
    let mut stack = vec![pid];
    while let Some(x) = stack.pop() {
        out.push(x);
        if let Some(k) = kids.get(&x) {
            stack.extend(k.iter().copied());
        }
    }
    out
}

fn errno_name(e: i32) -> String {
    match e {
        libc::ESRCH => "ESRCH".into(),
        libc::EPERM => "EPERM".into(),
        libc::EINVAL => "EINVAL".into(),
        n => format!("E{n}"),
    }
}

/// Signal the whole subtree so MCP servers / browsers don't get orphaned.
fn signal_tree(pid: i32, sig: i32) -> Vec<Value> {
    let pids = descendants(&snap().procs, pid);
    pids.into_iter()
        .map(|x| {
            if unsafe { libc::kill(x, sig) } == 0 {
                json!({ "pid": x, "ok": true })
            } else {
                let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                json!({ "pid": x, "ok": false, "error": errno_name(e) })
            }
        })
        .collect()
}

struct HibDeps;

impl hib::Deps for HibDeps {
    fn agents(&self) -> Vec<Agent> {
        snap().agents.clone()
    }
    fn rescan(&self) {
        sample();
    }
    fn start_ticks(&self, pid: i32) -> Option<u64> {
        snap().procs.get(&pid).map(|p| p.start_ticks)
    }
    fn children(&self, pid: i32) -> Vec<i32> {
        snap().procs.values().filter(|p| p.ppid == pid && p.state != "Z").map(|p| p.pid).collect()
    }
    fn signal_tree(&self, pid: i32, sig: i32) {
        signal_tree(pid, sig);
    }
}

// ------------------------------------------------------------------ http

type Resp = Response<std::io::Cursor<Vec<u8>>>;

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn json_resp(data: impl serde::Serialize, status: u16) -> Resp {
    Response::from_data(serde_json::to_vec(&data).unwrap_or_default())
        .with_status_code(status)
        .with_header(header("content-type", "application/json"))
        .with_header(header("cache-control", "no-store"))
}

fn ok(data: impl serde::Serialize) -> Resp {
    json_resp(data, 200)
}

fn err(status: u16, msg: impl std::fmt::Display) -> Resp {
    json_resp(json!({ "error": msg.to_string() }), status)
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (url_decode(k) == key).then(|| url_decode(v))
    })
}

fn find_agent(key: &str) -> Option<Agent> {
    snap().agents.iter().find(|a| a.key == key).cloned()
}

fn vstr_field(body: &Value, k: &str) -> String {
    match body.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(v) => util::js_string(v),
    }
}

fn handle(req: &mut Request) -> Resp {
    // Browsers always send Host, so a request without one isn't a website reaching in.
    let refused = req.headers().iter().find(|h| h.field.equiv("host")).filter(|h| !host_allowed(h.value.as_str(), extra_hosts()));
    if let Some(h) = refused {
        return err(403, format!("host {:?} isn't allowed; add it to REX_ALLOWED_HOSTS to open the dashboard with this name", h.value.as_str()));
    }
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let method = req.method().clone();

    if method == Method::Get {
        match path {
            "/api/snapshot" => {
                let sys = system_mem();
                let s = snap();
                let r = rex_snap();
                let mut rex = json!({ "ok": r.ok, "blocks": r.blocks.len(), "at": r.at, "server": if rex::rex_server().is_empty() { "local" } else { rex::rex_server() } });
                if let Some(e) = &r.error {
                    rex["error"] = json!(e);
                }
                return ok(json!({
                    "at": now_ms(),
                    "sampleMs": lock(&app().last_sample_ms).round(),
                    "system": sys,
                    "rex": rex,
                    "insights": global_insights(&s.agents, &sys),
                    "agents": s.agents.iter().map(|a| summary(a, false)).collect::<Vec<_>>(),
                }));
            }
            // Compact list for the Rex command palette (see rex/agent-monitor.lua).
            "/api/brief" => {
                let s = snap();
                let cfg = hib::config();
                let now = now_ms();
                let home = regex::Regex::new(r"^/home/[^/]+").unwrap();
                let mut list: Vec<&Agent> = s.agents.iter().filter(|a| a.kind != "service").collect();
                list.sort_by_key(|a| std::cmp::Reverse(a.pss_kb));
                let out: Vec<Value> = list
                    .into_iter()
                    .map(|a| {
                        let sess = hib::resolve_session(a);
                        let p = hib::plan_with(a, sess.as_ref(), &cfg);
                        let st = a.rex.as_ref().and_then(|r| r.block.app_state.as_deref());
                        let rex_idle = matches!(st, Some("idle") | Some("done"));
                        let idle = match &sess {
                            Some(s) => s.status == "idle",
                            None => rex_idle,
                        };
                        let since = match &sess {
                            Some(s) => s.last_active_at,
                            None => a.rex.as_ref().and_then(|r| r.block.app_updated_at.as_deref()).and_then(parse_iso_ms).unwrap_or(0.0),
                        };
                        let state = if st == Some("working") || sess.as_ref().is_some_and(|s| s.status == "busy") {
                            "working"
                        } else if idle {
                            "idle"
                        } else {
                            "unknown"
                        };
                        let title = sess
                            .as_ref()
                            .map(|s| s.title.clone())
                            .filter(|t| !t.is_empty())
                            .or_else(|| a.rex.as_ref().map(|r| r.block.title.clone()))
                            .unwrap_or_default();
                        json!({
                            "key": a.key,
                            "pid": a.pid,
                            "app": a.app_name,
                            "title": title,
                            "cwd": home.replace(&a.cwd, "~"),
                            "memMb": (a.pss_kb as f64 / 1024.0).round(),
                            "cpu": a.cpu_pct.round(),
                            "state": state,
                            "idleMin": if idle && since != 0.0 && !since.is_nan() { json!(((now - since) / 60_000.0).floor()) } else { Value::Null },
                            "where": a.host.clone().or_else(|| a.rex.as_ref().map(|r| format!("{} › W{}", r.block.session_label, r.block.window_index))),
                            "sessionId": a.rex.as_ref().map(|r| r.block.session_id.clone()),
                            "blockId": a.rex.as_ref().map(|r| r.block.block_id.clone()),
                            "resumable": sess.is_some(),
                            "plan": { "state": p.state, "reason": p.reason },
                        })
                    })
                    .collect();
                return ok(out);
            }
            "/api/hibernate" => return ok(hib::view()),
            "/api/tokens" => return ok(tokens::report(&snap().agents)),
            "/api/capture" => {
                let key = query_param(query, "key").unwrap_or_default();
                let Some(a) = find_agent(&key) else { return err(404, "agent is not in a Rex block") };
                let Some(r) = &a.rex else { return err(404, "agent is not in a Rex block") };
                return match rex::capture(&r.block.session_id, &r.block.block_id, 120) {
                    Ok(text) => ok(json!({ "text": text })),
                    Err(e) => err(500, e),
                };
            }
            _ => {}
        }
        if let Some(key) = path.strip_prefix("/api/agent/") {
            let valid = key.split_once(':').is_some_and(|(p, t)| {
                !p.is_empty() && !t.is_empty() && p.bytes().all(|c| c.is_ascii_digit()) && t.bytes().all(|c| c.is_ascii_digit())
            });
            if valid {
                let s = snap();
                let Some(a) = s.agents.iter().find(|x| x.key == key) else {
                    return err(404, "agent not found (it may have exited)");
                };
                let tree = lock(&app().sampler).builder.tree_rows(a, &s.procs);
                let mut v = summary(a, true);
                v.insert("fds".into(), json!(count_fds(a.pid)));
                v.insert("tree".into(), json!(tree));
                return ok(v);
            }
        }
    }

    if method == Method::Post && path.starts_with("/api/") {
        // Requests that change anything must carry this header. Browsers can't add custom
        // headers cross-origin without a CORS preflight (which we never approve), so other
        // sites can't trigger a kill through your browser.
        let guarded = req.headers().iter().any(|h| h.field.equiv("x-rex-agents") && h.value.as_str() == "1");
        if !guarded {
            return err(403, "missing x-rex-agents header");
        }
        let mut raw = String::new();
        let _ = req.as_reader().take(1 << 20).read_to_string(&mut raw);
        let body: Value = serde_json::from_str(&raw).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));

        match path {
            "/api/kill" => {
                let pid = util::js_number(body.get("pid").unwrap_or(&Value::Null));
                let st = util::js_number(body.get("startTicks").unwrap_or(&Value::Null));
                let sig = if body.get("signal").and_then(Value::as_str) == Some("KILL") { libc::SIGKILL } else { libc::SIGTERM };
                let sig_name = if sig == libc::SIGKILL { "SIGKILL" } else { "SIGTERM" };
                let valid = pid.fract() == 0.0 && pid > 1.0 && pid < i32::MAX as f64 && st.fract() == 0.0 && st >= 0.0;
                let loc = if valid { locate(&snap(), pid as i32, st as u64) } else { None };
                let Some((agent, is_root)) = loc else {
                    return err(404, "That process isn't part of a tracked agent, or it has already exited.");
                };
                // Save History before the process is gone, so a manual Stop still
                // leaves a resume-able record. Component kills leave the agent running.
                if is_root {
                    hib::record_stop(&agent, if sig == libc::SIGKILL { "kill" } else { "stop" });
                }
                let results = signal_tree(pid as i32, sig);
                println!(
                    "[kill] {sig_name} {} pid={} ({}) -> {} procs",
                    if is_root { "agent" } else { "component" },
                    pid as i32,
                    agent.app_name,
                    results.len()
                );
                later(600, sample);
                return ok(json!({ "ok": true, "signal": sig_name, "results": results }));
            }
            "/api/hibernate/config" => return ok(hib::update_config(&body)),
            "/api/hibernate/now" => {
                let Some(a) = find_agent(&vstr_field(&body, "key")) else {
                    return err(404, "agent not found (it may have exited)");
                };
                return match hib::hibernate(&a, "manual", &HibDeps) {
                    Ok(entry) => ok(json!({ "ok": true, "entry": entry })),
                    Err(e) => err(400, e),
                };
            }
            "/api/hibernate/keep" => {
                let id = vstr_field(&body, "sessionId");
                if id.is_empty() {
                    return err(400, "sessionId required");
                }
                let keep = body.get("keep").is_some_and(util::truthy);
                return ok(hib::set_keep_alive(&id, keep));
            }
            "/api/hibernate/resume" => {
                return match hib::resume(&vstr_field(&body, "id")) {
                    Ok((entry, block_id)) => {
                        later(1500, || {
                            refresh_rex();
                            sample();
                        });
                        let mut v = json!({ "ok": true, "entry": entry });
                        if let Some(b) = block_id {
                            v["blockId"] = json!(b);
                        }
                        ok(v)
                    }
                    Err(e) => err(400, e),
                };
            }
            "/api/hibernate/remove" => {
                hib::remove_entry(&vstr_field(&body, "id"));
                return ok(json!({ "ok": true }));
            }
            "/api/rex/focus" | "/api/rex/close" => {
                let a = find_agent(&vstr_field(&body, "key"));
                let Some((a, r)) = a.as_ref().and_then(|a| a.rex.as_ref().map(|r| (a, r))) else {
                    return err(404, "agent is not in a Rex block");
                };
                let res = if path.ends_with("focus") {
                    rex::focus_block(&r.block.session_id, &r.block.block_id)
                } else {
                    let res = rex::close_block(&r.block.session_id, &r.block.block_id);
                    if res.is_ok() {
                        hib::record_stop(a, "block");
                        println!("[close] rex block {} ({} pid={})", r.block.block_id, a.app_name, a.pid);
                        later(500, || {
                            refresh_rex();
                            sample();
                        });
                    }
                    res
                };
                return match res {
                    Ok(_) => ok(json!({ "ok": true })),
                    Err(e) => err(500, e),
                };
            }
            _ => return err(404, "not found"),
        }
    }

    static_file(path)
}

// ------------------------------------------------------------------ static files

const EMBEDDED_TEXT: &[(&str, &str, &str)] = &[
    ("index.html", "text/html;charset=utf-8", include_str!("../public/index.html")),
    ("app.js", "text/javascript;charset=utf-8", include_str!("../public/app.js")),
    ("logos.js", "text/javascript;charset=utf-8", include_str!("../public/logos.js")),
    ("style.css", "text/css;charset=utf-8", include_str!("../public/style.css")),
    ("favicon.svg", "image/svg+xml", include_str!("../public/favicon.svg")),
];

const EMBEDDED_BIN: &[(&str, &str, &[u8])] = &[
    ("favicon.ico", "image/x-icon", include_bytes!("../public/favicon.ico")),
    ("favicon-16.png", "image/png", include_bytes!("../public/favicon-16.png")),
    ("favicon-32.png", "image/png", include_bytes!("../public/favicon-32.png")),
    ("favicon-48.png", "image/png", include_bytes!("../public/favicon-48.png")),
    ("apple-touch-icon.png", "image/png", include_bytes!("../public/apple-touch-icon.png")),
    ("icon-192.png", "image/png", include_bytes!("../public/icon-192.png")),
];

fn content_type(name: &str) -> &'static str {
    match Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html;charset=utf-8",
        "js" | "mjs" => "text/javascript;charset=utf-8",
        "css" => "text/css;charset=utf-8",
        "json" => "application/json;charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// Set REX_AGENTS_PUBLIC to serve the UI from disk (handy while editing it);
/// otherwise the copy built into the binary is used.
fn public_dir() -> Option<&'static PathBuf> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| std::env::var("REX_AGENTS_PUBLIC").ok().filter(|s| !s.is_empty()).map(PathBuf::from)).as_ref()
}

fn static_file(path: &str) -> Resp {
    let name = if path == "/" { "index.html".to_string() } else { url_decode(path).replace("..", "") };
    let name = name.trim_start_matches('/');
    if let Some(dir) = public_dir() {
        if let Ok(data) = std::fs::read(dir.join(name)) {
            return Response::from_data(data).with_header(header("content-type", content_type(name)));
        }
    } else if let Some((_, ct, body)) = EMBEDDED_TEXT.iter().find(|(n, _, _)| *n == name) {
        return Response::from_data(body.as_bytes().to_vec()).with_header(header("content-type", ct));
    } else if let Some((_, ct, body)) = EMBEDDED_BIN.iter().find(|(n, _, _)| *n == name) {
        return Response::from_data(body.to_vec()).with_header(header("content-type", ct));
    }
    Response::from_data(b"not found".to_vec()).with_status_code(404)
}

// ------------------------------------------------------------------ main

fn serve(server: Server) {
    for mut req in server.incoming_requests() {
        thread::spawn(move || {
            let resp = handle(&mut req);
            let _ = req.respond(resp);
        });
    }
}

fn watch_tailscale(port: u16, already: Vec<String>) {
    let mut bound: Vec<String> = already;
    let mut warned_missing = false;
    loop {
        let addrs = tailscale_addrs();
        if addrs.is_empty() {
            if !warned_missing {
                eprintln!("Tailscale is not up yet; the dashboard stays on localhost until a Tailscale address appears.");
                warned_missing = true;
            }
        } else {
            warned_missing = false;
        }
        for addr in addrs {
            if bound.iter().any(|h| h == &addr) {
                continue;
            }
            match bind_http(&addr, port) {
                Ok(server) => {
                    println!("Tailscale -> {}", http_url(&addr, port));
                    bound.push(addr);
                    thread::spawn(move || serve(server));
                }
                Err(e) => eprintln!("Couldn't listen on Tailscale {addr}:{port}: {e}"),
            }
        }
        thread::sleep(Duration::from_secs(3));
    }
}

fn main() {
    let port = requested_port();
    let host = requested_host();
    let mode = listen_mode();

    let cfg = hib::init();
    refresh_rex();
    sample();
    every(SAMPLE_MS, sample);
    every(REX_MS, refresh_rex);

    // Check for idle agents once a minute (first check 30s after start, once Rex data has settled).
    // Runs on its own thread, so a slow close never overlaps the next check.
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(30));
        loop {
            hib::tick(&HibDeps);
            thread::sleep(Duration::from_secs(60));
        }
    });

    let server = match bind_http(&host, port) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Couldn't listen on {host}:{port}: {e}");
            eprintln!("Port {port} is reserved for Rex Agent Monitor. Stop the other process using it, or set PORT to a free port.");
            std::process::exit(1);
        }
    };

    let r = rex_snap();
    println!(
        "Rex Agent Monitor -> {}  (sampling every {}s, rex: {})",
        http_url(&host, port),
        SAMPLE_MS / 1000,
        if r.ok { format!("{} blocks", r.blocks.len()) } else { r.error.clone().unwrap_or_default() }
    );
    println!(
        "Auto-close: {}",
        if cfg.enabled {
            format!("on, after {}h idle{}", cfg.idle_hours, if cfg.dry_run { " (DRY RUN - nothing will be closed)" } else { "" })
        } else {
            "off".into()
        }
    );

    if mode == ListenMode::Tailscale && !covers_all_interfaces(&host) {
        let already = unique_hosts(std::iter::once(host.clone()));
        thread::spawn(move || watch_tailscale(port, already));
        println!("Tailscale listen is on: other devices on this tailnet can open the dashboard on port {port}.");
    } else if mode == ListenMode::Tailscale {
        println!("Listening on every interface, so Tailscale devices can use this machine's Tailscale address on port {port}.");
    }

    serve(server);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpStream;

    /// Send one raw request to a real server on a free port; returns (status, whole response).
    /// Only use routes that don't touch the config or History, which belong to the user.
    fn request(method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let worker = thread::spawn(move || {
            let mut req = server.recv().unwrap();
            let resp = handle(&mut req);
            req.respond(resp).unwrap();
        });
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(c, "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()).unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).unwrap();
        worker.join().unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        (text.split(' ').nth(1).unwrap().parse().unwrap(), text)
    }

    const LOCAL: &str = "Host: 127.0.0.1:18742\r\n";

    #[test]
    fn serves_the_dashboard() {
        let (status, page) = request("GET", "/", LOCAL, "");
        assert_eq!(status, 200);
        assert!(page.contains("Agent Monitor"));
        for (name, _, _) in EMBEDDED_TEXT {
            assert_eq!(request("GET", &format!("/{name}"), LOCAL, "").0, 200, "{name}");
        }
        assert_eq!(request("GET", "/nope", LOCAL, "").0, 404);
    }

    #[test]
    fn refuses_other_host_names() {
        let evil = "Host: evil.example\r\nx-rex-agents: 1\r\n";
        assert_eq!(request("GET", "/", evil, "").0, 403);
        assert_eq!(request("GET", "/api/snapshot", evil, "").0, 403);
        assert_eq!(request("POST", "/api/kill", evil, "{}").0, 403);
    }

    #[test]
    fn changes_need_the_header() {
        assert_eq!(request("POST", "/api/kill", LOCAL, "{}").0, 403);
        let with = format!("{LOCAL}x-rex-agents: 1\r\n");
        // Past the guard, but nothing is tracked, so there's nothing it may signal.
        let me = std::process::id();
        for body in ["{}".to_string(), r#"{"pid":1,"startTicks":0}"#.into(), format!(r#"{{"pid":{me},"startTicks":0}}"#)] {
            assert_eq!(request("POST", "/api/kill", &with, &body).0, 404, "{body}");
        }
    }

    #[test]
    fn only_tracked_processes_can_be_signalled() {
        let me = std::process::id() as i32;
        let procs = scan_all();
        let start = procs[&me].start_ticks;
        let mut s = Snap { procs, agents: vec![] };
        assert!(locate(&s, me, start).is_none(), "not part of an agent");
        s.agents.push(hib::test_agent(me));
        assert!(locate(&s, me, start).is_some_and(|(_, root)| root));
        assert!(locate(&s, me, start + 1).is_none(), "the pid was reused");
        assert!(locate(&s, i32::MAX, start).is_none(), "no such process");
    }
}
