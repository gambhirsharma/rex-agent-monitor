// Auto-hibernate: close agents that have been idle for N hours, remember them in a
// history (title + where they were), and bring them back with one click.
use crate::agents::Agent;
use crate::rex;
use crate::util::{base36, js_number, js_string, local_time_string, now_ms, parse_iso_ms, random, take_chars, truthy, vstr};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread::sleep;
use std::time::Duration;

// ------------------------------------------------------------------ persistence

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub enabled: bool,
    pub idle_hours: f64,
    pub dry_run: bool,     // log what would be closed, close nothing
    pub close_block: bool, // also close the Rex block once the agent has exited
    pub keep_alive: Vec<String>, // session IDs the user pinned
}

impl Default for Config {
    fn default() -> Self {
        Config { enabled: true, idle_hours: 4.0, dry_run: false, close_block: true, keep_alive: vec![] }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub id: String,
    pub app: String,
    pub app_name: String,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub rex_session_id: Option<String>,
    pub rex_session_label: Option<String>,
    pub rex_window_index: Option<i64>,
    pub started_at: f64,
    pub last_active_at: f64,
    pub hibernated_at: f64,
    pub mem_kb: i64,
    pub proc_count: i64,
    pub resume_cmd: Vec<String>,
    pub trigger: String, // auto | manual
    pub status: String,  // hibernated | resumed
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resumed_at: Option<f64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct LogLine {
    pub at: f64,
    pub text: String,
}

pub struct Store {
    pub config: Config,
    pub history: Vec<HistoryEntry>,
    pub log: Vec<LogLine>,
}

pub fn data_dir() -> &'static PathBuf {
    static D: OnceLock<PathBuf> = OnceLock::new();
    D.get_or_init(|| match std::env::var("REX_AGENTS_DATA") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => Path::new(env!("CARGO_MANIFEST_DIR")).join("data"),
    })
}

fn config_file() -> PathBuf {
    data_dir().join("config.json")
}
fn history_file() -> PathBuf {
    data_dir().join("history.json")
}

fn write_json<T: Serialize>(file: &Path, data: &T) {
    let tmp = file.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(data).unwrap_or_else(|_| "null".into());
    // atomic replace
    if let Err(e) = fs::write(&tmp, body).and_then(|_| fs::rename(&tmp, file)) {
        eprintln!("[hibernate] couldn't write {}: {e}", file.display());
    }
}

fn store() -> MutexGuard<'static, Store> {
    static S: OnceLock<Mutex<Store>> = OnceLock::new();
    S.get_or_init(|| {
        let _ = fs::create_dir_all(data_dir());
        let cf = config_file();
        let config: Config = fs::read_to_string(&cf).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        if !cf.exists() {
            write_json(&cf, &config);
        }
        let history = fs::read_to_string(history_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Mutex::new(Store { config, history, log: vec![] })
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

/// Load config and history now (so startup messages are right and the file exists).
pub fn init() -> Config {
    store().config.clone()
}

pub fn config() -> Config {
    store().config.clone()
}

pub fn view() -> Value {
    let s = store();
    serde_json::json!({
        "config": s.config,
        "history": s.history,
        "log": &s.log[..s.log.len().min(50)],
    })
}

fn say(text: String) {
    println!("[hibernate] {text}");
    let mut s = store();
    s.log.insert(0, LogLine { at: now_ms(), text });
    s.log.truncate(200);
}

/// Apply a JSON patch; fields with the wrong type or out of range are ignored.
pub fn update_config(patch: &Value) -> Config {
    let mut s = store();
    let mut next = s.config.clone();
    if let Some(b) = patch.get("enabled").and_then(Value::as_bool) {
        next.enabled = b;
    }
    if let Some(b) = patch.get("dryRun").and_then(Value::as_bool) {
        next.dry_run = b;
    }
    if let Some(b) = patch.get("closeBlock").and_then(Value::as_bool) {
        next.close_block = b;
    }
    if let Some(h) = patch.get("idleHours").and_then(Value::as_f64) {
        if (0.25..=168.0).contains(&h) {
            next.idle_hours = h;
        }
    }
    if let Some(arr) = patch.get("keepAlive").and_then(Value::as_array) {
        next.keep_alive = arr.iter().filter_map(|x| x.as_str().map(String::from)).collect();
    }
    s.config = next.clone();
    write_json(&config_file(), &s.config);
    next
}

pub fn set_keep_alive(session_id: &str, keep: bool) -> Config {
    let mut set: Vec<String> = config().keep_alive;
    set.retain(|x| x != session_id);
    if keep {
        set.push(session_id.to_string());
    }
    update_config(&serde_json::json!({ "keepAlive": set }))
}

fn save_history(s: &Store) {
    write_json(&history_file(), &s.history);
}

// ------------------------------------------------------------------ session resolution

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub session_id: String,
    pub title: String,
    pub status: &'static str, // idle | busy | unknown
    pub last_active_at: f64,  // ms epoch of the last state change / activity
    pub resume_cmd: Vec<String>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn rex_title(a: &Agent) -> Option<&str> {
    a.rex.as_ref().map(|r| r.block.title.as_str())
}

fn claude_session(a: &Agent) -> Option<SessionInfo> {
    let txt = fs::read_to_string(home().join(".claude").join("sessions").join(format!("{}.json", a.pid))).ok()?;
    let d: Value = serde_json::from_str(&txt).ok()?;
    let sid = d.get("sessionId").filter(|v| truthy(v))?;
    // procStart guards against a recycled PID pointing at a stale file.
    let proc_start = d.get("procStart").map(js_string).unwrap_or_else(|| "undefined".into());
    if proc_start != a.start_ticks.to_string() {
        return None;
    }
    if let Some(k) = d.get("kind").filter(|v| truthy(v)) {
        if k.as_str() != Some("interactive") {
            return None; // SDK / background sessions aren't ours to close
        }
    }
    let title = d
        .get("name")
        .filter(|v| truthy(v))
        .map(js_string)
        .or_else(|| rex_title(a).filter(|t| !t.is_empty()).map(String::from))
        .unwrap_or_else(|| "Claude Code session".into());
    let status = match d.get("status") {
        Some(Value::String(s)) if s == "idle" => "idle",
        Some(v) if truthy(v) => "busy",
        _ => "unknown",
    };
    let last = ["statusUpdatedAt", "updatedAt"]
        .iter()
        .find_map(|k| d.get(*k).filter(|v| truthy(v)))
        .map(js_number)
        .unwrap_or(a.started_at);
    let sid = js_string(sid);
    Some(SessionInfo {
        resume_cmd: vec!["claude".into(), "--resume".into(), sid.clone()],
        session_id: sid,
        title,
        status,
        last_active_at: last,
    })
}

fn oc_db() -> &'static Mutex<Option<Connection>> {
    static DB: OnceLock<Mutex<Option<Connection>>> = OnceLock::new();
    DB.get_or_init(|| Mutex::new(None))
}

struct OcRow {
    id: String,
    title: String,
    time_updated: f64,
    time_idle: Option<f64>,
    time_busy: Option<f64>,
}

fn opencode_session(a: &Agent) -> Option<SessionInfo> {
    // opencode doesn't record which TUI process shows which session, but Rex's tab title
    // does ("OC | <session title>"). Match that title within the agent's folder.
    static PREFIX: OnceLock<regex::Regex> = OnceLock::new();
    let re = PREFIX.get_or_init(|| regex::Regex::new(r"^OC\s*\|\s*").unwrap());
    let full = rex_title(a)?;
    let tab_title = re.replace(full, "").trim().to_string();
    if tab_title.is_empty() || tab_title == full {
        return None;
    }
    // Rex shortens long titles with "…", so match those by prefix.
    let truncated = tab_title.ends_with('…');
    let prefix = tab_title.strip_suffix('…').unwrap_or(&tab_title).to_string();

    let mut guard = oc_db().lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let path = home().join(".local").join("share").join("opencode").join("opencode.db");
        *guard = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok();
    }
    let db = guard.as_ref()?;
    let q = |table: &str, extra: &str| -> rusqlite::Result<Vec<OcRow>> {
        let sql = format!(
            "select id, title, time_updated, {extra} from {table}
             where directory = ?1 and parent_id is null and time_archived is null
               and (title = ?2 or (?3 and substr(title, 1, length(?4)) = ?4))
             order by time_updated desc limit 2"
        );
        let mut st = db.prepare_cached(&sql)?;
        let rows = st.query_map(rusqlite::params![a.cwd, tab_title, truncated as i64, prefix], |r| {
            Ok(OcRow {
                id: r.get(0)?,
                title: r.get(1)?,
                time_updated: r.get::<_, f64>(2)?,
                time_idle: r.get::<_, Option<f64>>(3)?,
                time_busy: r.get::<_, Option<f64>>(4)?,
            })
        })?;
        rows.collect()
    };
    // Newer opencode keeps sessions in session_v2; older versions in session.
    let mut rows = q("session_v2", "time_idle, time_busy").unwrap_or_default();
    if rows.is_empty() {
        rows = q("session", "null as time_idle, null as time_busy").ok()?;
    }
    if rows.len() != 1 {
        return None; // ambiguous or missing: don't guess
    }
    let r = rows.remove(0);
    let st = a.rex.as_ref().and_then(|x| x.block.app_state.as_deref()).filter(|s| !s.is_empty());
    let rex_since = a.rex.as_ref().and_then(|x| x.block.app_updated_at.as_deref()).and_then(parse_iso_ms).unwrap_or(0.0);
    let db_busy = r.time_busy.is_some_and(|b| r.time_idle.is_none_or(|i| b > i));
    let rex_idle = matches!(st, Some("idle") | Some("done"));
    let status = if db_busy || (st.is_some() && !rex_idle) {
        "busy"
    } else if rex_idle || r.time_idle.is_some() {
        "idle"
    } else {
        "unknown"
    };
    Some(SessionInfo {
        resume_cmd: vec!["opencode".into(), "-s".into(), r.id.clone()],
        session_id: r.id,
        title: r.title,
        status,
        last_active_at: r.time_updated.max(r.time_idle.unwrap_or(0.0)).max(rex_since),
    })
}

pub fn resolve_session(a: &Agent) -> Option<SessionInfo> {
    match a.app.as_str() {
        "claude-code" => claude_session(a),
        "opencode" => opencode_session(a),
        _ => None,
    }
}

// ------------------------------------------------------------------ eligibility

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub state: &'static str, // eligible | waiting | blocked | kept | off
    pub reason: String,
    pub closes_at: Option<f64>,
    pub title: Option<String>,
    pub session_id: Option<String>,
    pub last_active_at: Option<f64>,
}

pub fn plan(a: &Agent) -> Plan {
    plan_with(a, resolve_session(a).as_ref(), &config())
}

pub fn plan_with(a: &Agent, s: Option<&SessionInfo>, cfg: &Config) -> Plan {
    let mk = |state, reason: String, closes_at| Plan {
        state,
        reason,
        closes_at,
        title: s.map(|x| x.title.clone()),
        session_id: s.map(|x| x.session_id.clone()),
        last_active_at: s.map(|x| x.last_active_at),
    };
    if a.kind == "service" {
        return mk("blocked", "Background service".into(), None);
    }
    if let Some(host) = &a.host {
        return mk("blocked", format!("Managed by {host}"), None);
    }
    let Some(s) = s else {
        return mk("blocked", "Can't find a session to resume it from, so it's left alone".into(), None);
    };
    if cfg.keep_alive.contains(&s.session_id) {
        return mk("kept", "Pinned: never auto-close".into(), None);
    }
    if a.tree_pids.contains(&(std::process::id() as i32)) {
        return mk("blocked", "This dashboard is running inside it".into(), None);
    }
    if s.status != "idle" || a.rex.as_ref().and_then(|r| r.block.app_state.as_deref()) == Some("working") {
        return mk("blocked", "Working".into(), None);
    }
    if let Some(job) = a.components.iter().find(|c| c.category == "shell" || c.category == "subagent") {
        return mk("blocked", format!("Has a running command: {}", job.label.strip_prefix("Shell: ").unwrap_or(&job.label)), None);
    }
    let recent = &a.history[a.history.len().saturating_sub(30)..];
    let avg_cpu = recent.iter().map(|p| p.cpu).sum::<f64>() / recent.len().max(1) as f64;
    if avg_cpu > 15.0 {
        return mk("blocked", format!("Busy CPU ({}%)", avg_cpu.round()), None);
    }

    let closes_at = s.last_active_at + cfg.idle_hours * 3_600_000.0;
    if !cfg.enabled {
        return mk("off", "Auto-close is off".into(), Some(closes_at));
    }
    if now_ms() >= closes_at {
        mk("eligible", format!("Idle for more than {}h", cfg.idle_hours), Some(closes_at))
    } else {
        mk("waiting", "Idle".into(), Some(closes_at))
    }
}

// ------------------------------------------------------------------ actions

/// What hibernate needs from the sampler (kept as a trait so it stays testable).
pub trait Deps: Sync {
    fn agents(&self) -> Vec<Agent>;
    fn rescan(&self);
    fn start_ticks(&self, pid: i32) -> Option<u64>;
    fn children(&self, pid: i32) -> Vec<i32>;
    fn signal_tree(&self, pid: i32, sig: i32);
}

fn busy() -> MutexGuard<'static, HashSet<String>> {
    static B: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    B.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn new_id() -> String {
    let r = (random() * 36f64.powi(5)) as u64;
    format!("{}-{:0>5}", base36(now_ms() as u64), base36(r))
}

pub fn hibernate(a: &Agent, trigger: &str, deps: &dyn Deps) -> Result<HistoryEntry, String> {
    if busy().contains(&a.key) {
        return Err("already closing".into());
    }
    let s = resolve_session(a).ok_or("Can't find this agent's session, so it couldn't be resumed later. Not closing it.")?;
    if !busy().insert(a.key.clone()) {
        return Err("already closing".into());
    }
    let r = do_hibernate(a, &s, trigger, deps);
    busy().remove(&a.key);
    r
}

fn do_hibernate(a: &Agent, s: &SessionInfo, trigger: &str, deps: &dyn Deps) -> Result<HistoryEntry, String> {
    // 1. Record first, so the history survives even if closing goes wrong.
    let entry = HistoryEntry {
        id: new_id(),
        app: a.app.clone(),
        app_name: a.app_name.clone(),
        session_id: s.session_id.clone(),
        title: s.title.clone(),
        cwd: a.cwd.clone(),
        rex_session_id: a.rex.as_ref().map(|r| r.block.session_id.clone()),
        rex_session_label: a.rex.as_ref().map(|r| r.block.session_label.clone()),
        rex_window_index: a.rex.as_ref().map(|r| r.block.window_index),
        started_at: a.started_at,
        last_active_at: s.last_active_at,
        hibernated_at: now_ms(),
        mem_kb: a.pss_kb,
        proc_count: a.proc_count as i64,
        resume_cmd: s.resume_cmd.clone(),
        trigger: trigger.into(),
        status: "hibernated".into(),
        resumed_at: None,
    };
    {
        let mut st = store();
        // Re-closing a resumed session replaces its old entry instead of duplicating it.
        st.history.retain(|h| h.session_id != s.session_id);
        st.history.insert(0, entry.clone());
        save_history(&st);
    }

    // 2. Stop the agent and everything it started; force-kill stragglers after 5s.
    //    Start times are remembered so a recycled PID is never hit.
    let ticks: Vec<(i32, Option<u64>)> = a.tree_pids.iter().map(|&p| (p, deps.start_ticks(p))).collect();
    deps.signal_tree(a.pid, libc::SIGTERM);
    for _ in 0..10 {
        if !crate::procs::is_alive(a.pid, a.start_ticks) {
            break;
        }
        sleep(Duration::from_millis(500));
    }
    deps.rescan();
    for (p, t) in ticks {
        if let Some(t) = t {
            if crate::procs::is_alive(p, t) {
                unsafe { libc::kill(p, libc::SIGKILL) };
            }
        }
    }

    // 3. Close the Rex block too, but only if nothing else is left running in its shell.
    if let Some(r) = &a.rex {
        if config().close_block {
            if let Some(shell) = r.block.shell_pid {
                sleep(Duration::from_millis(300));
                deps.rescan();
                if deps.children(shell).is_empty() {
                    // Blocks opened by Resume close on their own when the agent exits, so "not found" is fine.
                    if let Err(e) = rex::close_block(&r.block.session_id, &r.block.block_id) {
                        static NOT_FOUND: OnceLock<regex::Regex> = OnceLock::new();
                        if !NOT_FOUND.get_or_init(|| regex::Regex::new(r"(?i)not.?found").unwrap()).is_match(&e) {
                            say(format!("Couldn't close Rex block: {e}"));
                        }
                    }
                }
            }
        }
    }
    let where_ = match &a.rex {
        Some(r) => format!("{} › W{}", r.block.session_label, r.block.window_index),
        None => a.cwd.clone(),
    };
    say(format!(
        "{} {} \"{}\" ({where_}), freed about {} MB",
        if trigger == "auto" { "Auto-closed" } else { "Closed" },
        a.app_name,
        s.title,
        (a.pss_kb as f64 / 1024.0).round()
    ));
    Ok(entry)
}

pub fn resume(id: &str) -> Result<(HistoryEntry, Option<String>), String> {
    let entry = store().history.iter().find(|h| h.id == id).cloned().ok_or("No such history entry")?;
    if !Path::new(&entry.cwd).exists() {
        return Err(format!("The folder {} no longer exists", entry.cwd));
    }

    // Reopen in the same Rex session if it still exists, otherwise in the default session.
    let sessions = rex::api("session.list", None, None).ok();
    let in_session = entry.rex_session_id.as_deref().filter(|sid| {
        sessions
            .as_ref()
            .and_then(|s| s.get("sessions"))
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|x| vstr(x, "session_id") == Some(sid)))
    });
    let label = take_chars(&entry.title, 60);
    let out = rex::run(&entry.resume_cmd, in_session, &entry.cwd, Some(&label))?;

    let updated = {
        let mut st = store();
        let e = st.history.iter_mut().find(|h| h.id == id).ok_or("No such history entry")?;
        e.status = "resumed".into();
        e.resumed_at = Some(now_ms());
        let e = e.clone();
        save_history(&st);
        e
    };
    say(format!(
        "Resumed {} \"{}\"{}",
        updated.app_name,
        updated.title,
        if in_session.is_some() { format!(" in {}", updated.rex_session_label.as_deref().unwrap_or("")) } else { String::new() }
    ));
    let block_id = out
        .as_ref()
        .and_then(|o| o.get("block_ids"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(String::from);
    Ok((updated, block_id))
}

pub fn remove_entry(id: &str) {
    let mut st = store();
    st.history.retain(|h| h.id != id);
    save_history(&st);
}

// ------------------------------------------------------------------ scheduler

pub fn tick(deps: &dyn Deps) {
    static NOTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let cfg = config();
    if !cfg.enabled {
        return;
    }
    for a in deps.agents() {
        let p = plan(&a);
        if p.state != "eligible" {
            continue;
        }
        if config().dry_run {
            let first = NOTED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).insert(a.key.clone());
            if first {
                say(format!(
                    "[dry run] Would close {} \"{}\" (idle since {})",
                    a.app_name,
                    p.title.unwrap_or_default(),
                    local_time_string(p.last_active_at.unwrap_or(0.0))
                ));
            }
            continue;
        }
        if let Err(e) = hibernate(&a, "auto", deps) {
            say(format!("Couldn't close {} pid {}: {e}", a.app_name, a.pid));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::HistPoint;

    fn agent() -> Agent {
        Agent {
            key: "1:1".into(),
            pid: 1,
            start_ticks: 1,
            app: "claude-code".into(),
            app_name: "Claude Code".into(),
            kind: "agent",
            cmd: "claude".into(),
            cwd: "/tmp".into(),
            started_at: 0.0,
            pss_kb: 0,
            rss_kb: 0,
            swap_kb: 0,
            cpu_pct: 0.0,
            proc_count: 1,
            threads: 1,
            self_: crate::agents::SelfStats { pss_kb: 0, anon_kb: 0, rss_kb: 0, cpu_pct: 0.0, swap_kb: 0 },
            components: vec![],
            rex: None,
            host: None,
            parent_desc: String::new(),
            hints: vec![],
            history: vec![HistPoint { t: 0.0, mem: 0, cpu: 1.0 }],
            growth_kb_per_min: None,
            tree_pids: vec![1],
        }
    }

    fn session(status: &'static str, last: f64) -> SessionInfo {
        SessionInfo { session_id: "s".into(), title: "t".into(), status, last_active_at: last, resume_cmd: vec![] }
    }

    #[test]
    fn plans() {
        let a = agent();
        let cfg = Config::default();
        assert_eq!(plan_with(&a, None, &cfg).state, "blocked");
        assert_eq!(plan_with(&a, Some(&session("busy", 0.0)), &cfg).state, "blocked");
        assert_eq!(plan_with(&a, Some(&session("idle", 0.0)), &cfg).state, "eligible");
        assert_eq!(plan_with(&a, Some(&session("idle", now_ms())), &cfg).state, "waiting");
        let kept = Config { keep_alive: vec!["s".into()], ..Config::default() };
        assert_eq!(plan_with(&a, Some(&session("idle", 0.0)), &kept).state, "kept");
        let off = Config { enabled: false, ..Config::default() };
        assert_eq!(plan_with(&a, Some(&session("idle", 0.0)), &off).state, "off");
        let mut hosted = agent();
        hosted.host = Some("T3 Code".into());
        assert_eq!(plan_with(&hosted, Some(&session("idle", 0.0)), &cfg).state, "blocked");
        let mut hot = agent();
        hot.history = vec![HistPoint { t: 0.0, mem: 0, cpu: 50.0 }];
        assert_eq!(plan_with(&hot, Some(&session("idle", 0.0)), &cfg).state, "blocked");
    }

    #[test]
    fn config_defaults_and_history_shape() {
        let c: Config = serde_json::from_str(r#"{"idleHours": 2}"#).unwrap();
        assert!(c.enabled && c.close_block && !c.dry_run && c.idle_hours == 2.0);
        let h: Vec<HistoryEntry> = serde_json::from_str(
            r#"[{"id":"a","app":"claude-code","appName":"Claude Code","sessionId":"x","title":"t","cwd":"/",
                "rexSessionId":null,"rexSessionLabel":null,"rexWindowIndex":null,"startedAt":1797632160247.5,
                "lastActiveAt":1,"hibernatedAt":2,"memKb":3,"procCount":4,"resumeCmd":["claude"],
                "trigger":"auto","status":"hibernated"}]"#,
        )
        .unwrap();
        let back = serde_json::to_value(&h).unwrap();
        assert!(back[0].get("resumedAt").is_none());
        assert_eq!(back[0]["appName"], "Claude Code");
    }
}
