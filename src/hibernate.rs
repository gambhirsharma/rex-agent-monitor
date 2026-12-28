// Auto-hibernate: close agents that have been idle for N hours, remember them in a
// history (title + where they were), and bring them back with one click.
use crate::agents::Agent;
use crate::rex;
use crate::util::{base36, js_number, js_string, local_time_string, now_ms, parse_iso_ms, random, take_chars, truthy, vstr};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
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

/// Auto-close starts off: closing someone's agents has to be their choice.
impl Default for Config {
    fn default() -> Self {
        Config { enabled: false, idle_hours: 4.0, dry_run: false, close_block: true, keep_alive: vec![] }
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
    pub trigger: String, // auto | manual | stop | kill | block | exit
    pub status: String,  // hibernated | resumed
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resumed_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pid: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub where_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub rex_block_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub rex_block_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub rex_window_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub block_closed: Option<bool>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LogLine {
    pub at: f64,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub where_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_id: Option<String>,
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
        _ => default_data_dir(),
    })
}

#[cfg(not(feature = "packaged"))]
fn default_data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("data")
}

#[cfg(feature = "packaged")]
fn default_data_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".local/state"))
        .join("rex-agent-monitor")
}

fn config_file() -> PathBuf {
    data_dir().join("config.json")
}
fn history_file() -> PathBuf {
    data_dir().join("history.json")
}
fn db_file() -> PathBuf {
    data_dir().join("monitor.db")
}
fn activity_seed_file() -> PathBuf {
    data_dir().join("activity-seed.json")
}

fn write_json<T: Serialize>(file: &Path, data: &T) {
    let tmp = file.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(data).unwrap_or_else(|_| "null".into());
    // atomic replace
    if let Err(e) = fs::write(&tmp, body).and_then(|_| fs::rename(&tmp, file)) {
        eprintln!("[hibernate] couldn't write {}: {e}", file.display());
    }
}

fn open_db(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_millis(3000))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         CREATE TABLE IF NOT EXISTS history (
            id TEXT PRIMARY KEY,
            app TEXT NOT NULL,
            app_name TEXT NOT NULL,
            session_id TEXT NOT NULL,
            title TEXT NOT NULL,
            cwd TEXT NOT NULL,
            pid INTEGER,
            where_label TEXT,
            host TEXT,
            rex_session_id TEXT,
            rex_session_label TEXT,
            rex_window_index INTEGER,
            rex_window_label TEXT,
            rex_block_id TEXT,
            rex_block_title TEXT,
            started_at REAL NOT NULL,
            last_active_at REAL NOT NULL,
            hibernated_at REAL NOT NULL,
            mem_kb INTEGER NOT NULL,
            proc_count INTEGER NOT NULL,
            resume_cmd TEXT NOT NULL,
            trigger TEXT NOT NULL,
            status TEXT NOT NULL,
            resumed_at REAL,
            block_closed INTEGER
         );
         CREATE INDEX IF NOT EXISTS history_closed_at ON history(hibernated_at DESC);
         CREATE TABLE IF NOT EXISTS activity_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            at REAL NOT NULL,
            kind TEXT,
            text TEXT NOT NULL,
            title TEXT,
            app_name TEXT,
            cwd TEXT,
            where_label TEXT,
            history_id TEXT
         );
         CREATE INDEX IF NOT EXISTS activity_at ON activity_log(at DESC);",
    )?;
    Ok(conn)
}

fn db() -> MutexGuard<'static, Connection> {
    static DB: OnceLock<Mutex<Connection>> = OnceLock::new();
    DB.get_or_init(|| {
        let _ = fs::create_dir_all(data_dir());
        let conn = open_db(&db_file()).unwrap_or_else(|e| {
            eprintln!("[hibernate] couldn't open {}: {e}", db_file().display());
            open_db(Path::new(":memory:")).expect("in-memory sqlite")
        });
        migrate_into(&conn);
        Mutex::new(conn)
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

fn insert_history(conn: &Connection, e: &HistoryEntry) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO history (
            id, app, app_name, session_id, title, cwd, pid, where_label, host,
            rex_session_id, rex_session_label, rex_window_index, rex_window_label,
            rex_block_id, rex_block_title, started_at, last_active_at, hibernated_at,
            mem_kb, proc_count, resume_cmd, trigger, status, resumed_at, block_closed
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25)",
        rusqlite::params![
            e.id,
            e.app,
            e.app_name,
            e.session_id,
            e.title,
            e.cwd,
            e.pid,
            e.where_label,
            e.host,
            e.rex_session_id,
            e.rex_session_label,
            e.rex_window_index,
            e.rex_window_label,
            e.rex_block_id,
            e.rex_block_title,
            e.started_at,
            e.last_active_at,
            e.hibernated_at,
            e.mem_kb,
            e.proc_count,
            serde_json::to_string(&e.resume_cmd).unwrap_or_else(|_| "[]".into()),
            e.trigger,
            e.status,
            e.resumed_at,
            e.block_closed.map(|b| b as i64),
        ],
    )?;
    Ok(())
}

fn row_history(r: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    let resume: String = r.get(20)?;
    let closed: Option<i64> = r.get(24)?;
    Ok(HistoryEntry {
        id: r.get(0)?,
        app: r.get(1)?,
        app_name: r.get(2)?,
        session_id: r.get(3)?,
        title: r.get(4)?,
        cwd: r.get(5)?,
        pid: r.get(6)?,
        where_label: r.get(7)?,
        host: r.get(8)?,
        rex_session_id: r.get(9)?,
        rex_session_label: r.get(10)?,
        rex_window_index: r.get(11)?,
        rex_window_label: r.get(12)?,
        rex_block_id: r.get(13)?,
        rex_block_title: r.get(14)?,
        started_at: r.get(15)?,
        last_active_at: r.get(16)?,
        hibernated_at: r.get(17)?,
        mem_kb: r.get(18)?,
        proc_count: r.get(19)?,
        resume_cmd: serde_json::from_str(&resume).unwrap_or_default(),
        trigger: r.get(21)?,
        status: r.get(22)?,
        resumed_at: r.get(23)?,
        block_closed: closed.map(|n| n != 0),
    })
}

fn load_history(conn: &Connection) -> Vec<HistoryEntry> {
    let mut st = match conn.prepare(
        "SELECT id, app, app_name, session_id, title, cwd, pid, where_label, host,
                rex_session_id, rex_session_label, rex_window_index, rex_window_label,
                rex_block_id, rex_block_title, started_at, last_active_at, hibernated_at,
                mem_kb, proc_count, resume_cmd, trigger, status, resumed_at, block_closed
         FROM history ORDER BY hibernated_at DESC",
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[hibernate] couldn't read history: {e}");
            return vec![];
        }
    };
    st.query_map([], row_history).ok().map(|rows| rows.filter_map(|r| r.ok()).collect()).unwrap_or_default()
}

fn insert_log(conn: &Connection, line: &LogLine) {
    if let Err(e) = conn.execute(
        "INSERT INTO activity_log (at, kind, text, title, app_name, cwd, where_label, history_id)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        rusqlite::params![line.at, line.kind, line.text, line.title, line.app_name, line.cwd, line.where_label, line.history_id],
    ) {
        eprintln!("[hibernate] couldn't write activity log: {e}");
    }
    // Keep the on-disk log bounded; close records in `history` are kept.
    let _ = conn.execute(
        "DELETE FROM activity_log WHERE id NOT IN (SELECT id FROM activity_log ORDER BY at DESC LIMIT 2000)",
        [],
    );
}

fn load_log(conn: &Connection, limit: usize) -> Vec<LogLine> {
    let mut st = match conn.prepare(
        "SELECT at, text, kind, title, app_name, cwd, where_label, history_id
         FROM activity_log ORDER BY at DESC, id DESC LIMIT ?1",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    st.query_map([limit as i64], |r| {
        Ok(LogLine {
            at: r.get(0)?,
            text: r.get(1)?,
            kind: r.get(2)?,
            title: r.get(3)?,
            app_name: r.get(4)?,
            cwd: r.get(5)?,
            where_label: r.get(6)?,
            history_id: r.get(7)?,
        })
    })
    .ok()
    .map(|rows| rows.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

fn migrate_into(conn: &Connection) {
    let history_n: i64 = conn.query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0)).unwrap_or(0);
    if history_n == 0 {
        if let Ok(txt) = fs::read_to_string(history_file()) {
            if let Ok(rows) = serde_json::from_str::<Vec<HistoryEntry>>(&txt) {
                for e in &rows {
                    let _ = insert_history(conn, e);
                }
            }
        }
    }
    let log_n: i64 = conn.query_row("SELECT COUNT(*) FROM activity_log", [], |r| r.get(0)).unwrap_or(0);
    if log_n == 0 {
        if let Ok(txt) = fs::read_to_string(activity_seed_file()) {
            if let Ok(rows) = serde_json::from_str::<Vec<Value>>(&txt) {
                for row in rows {
                    let line = LogLine {
                        at: row.get("at").and_then(Value::as_f64).unwrap_or(0.0),
                        text: row.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                        kind: row.get("kind").and_then(Value::as_str).map(String::from).or_else(|| {
                            row.get("text").and_then(Value::as_str).filter(|t| t.contains("dry run")).map(|_| "dry-run".into())
                        }),
                        title: None,
                        app_name: None,
                        cwd: None,
                        where_label: None,
                        history_id: None,
                    };
                    if !line.text.is_empty() {
                        insert_log(conn, &line);
                    }
                }
            }
            let _ = fs::rename(activity_seed_file(), data_dir().join("activity-seed.json.imported"));
        }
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
        let conn_history = load_history(&db());
        let conn_log = load_log(&db(), 200);
        Mutex::new(Store { config, history: conn_history, log: conn_log })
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
    let config = store().config.clone();
    let conn = db();
    serde_json::json!({
        "config": config,
        "history": load_history(&conn),
        "log": load_log(&conn, 200),
        "dbPath": db_file(),
    })
}

fn say(text: String) {
    say_event(LogLine {
        at: now_ms(),
        text,
        kind: None,
        title: None,
        app_name: None,
        cwd: None,
        where_label: None,
        history_id: None,
    });
}

fn say_event(mut line: LogLine) {
    if line.at == 0.0 {
        line.at = now_ms();
    }
    println!("[hibernate] {}", line.text);
    let mut s = store();
    insert_log(&db(), &line);
    s.log.insert(0, line);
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

fn save_history_entry(e: &HistoryEntry) {
    if let Err(err) = insert_history(&db(), e) {
        eprintln!("[hibernate] couldn't save history: {err}");
    }
}

fn agent_where(a: &Agent) -> String {
    if let Some(host) = &a.host {
        return host.clone();
    }
    match &a.rex {
        Some(r) => format!("{} › W{}", r.block.session_label, r.block.window_index),
        None if !a.parent_desc.is_empty() => a.parent_desc.clone(),
        None => a.cwd.clone(),
    }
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

fn kiroish(app: &str) -> bool {
    matches!(app, "kiro" | "kiro-cli" | "q")
}

fn cwd_matches(agent: &str, session: &str) -> bool {
    !session.is_empty() && (agent == session || agent.starts_with(session) || session.starts_with(agent))
}

fn json_title(v: &Value) -> Option<String> {
    ["title", "name", "label"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from))
}

/// Newest Kiro session in this folder. Used for History titles and Resume;
/// auto-close still requires a Claude Code or opencode session.
fn kiro_session(a: &Agent) -> Option<SessionInfo> {
    let root = home().join(".kiro/sessions");
    let mut best: Option<(String, String, f64)> = None; // id, title, updated
    let consider = |id: String, title: String, cwd: &str, updated: f64, best: &mut Option<(String, String, f64)>| {
        if id.is_empty() || !cwd_matches(&a.cwd, cwd) {
            return;
        }
        if best.as_ref().is_none_or(|(_, _, prev)| updated >= *prev) {
            *best = Some((id, title, updated));
        }
    };
    if let Ok(entries) = fs::read_dir(root.join("cli")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(txt) = fs::read_to_string(&path) else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
            let id = v.get("session_id").and_then(Value::as_str).unwrap_or("").to_string();
            let cwd = v.get("cwd").and_then(Value::as_str).unwrap_or("");
            let updated = v.get("updated_at").and_then(Value::as_str).and_then(parse_iso_ms).unwrap_or(0.0);
            let title = json_title(&v).unwrap_or_default();
            consider(id, title, cwd, updated, &mut best);
        }
    }
    if let Ok(workspaces) = fs::read_dir(&root) {
        for workspace in workspaces.flatten() {
            let dir = workspace.path();
            if !dir.is_dir() || dir.file_name().and_then(|n| n.to_str()) == Some("cli") {
                continue;
            }
            let Ok(sessions) = fs::read_dir(&dir) else { continue };
            for session in sessions.flatten() {
                let path = session.path().join("session.json");
                let Ok(txt) = fs::read_to_string(&path) else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
                let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                let cwd = v
                    .get("workspacePaths")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .or_else(|| v.get("rootPaths").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str))
                    .unwrap_or("");
                let updated = v.get("lastModifiedAt").and_then(Value::as_str).and_then(parse_iso_ms).unwrap_or(0.0);
                let title = json_title(&v).unwrap_or_default();
                consider(id, title, cwd, updated, &mut best);
            }
        }
    }
    let (id, stored_title, updated) = best?;
    let title = if !stored_title.is_empty() {
        stored_title
    } else {
        rex_title(a)
            .filter(|t| !t.is_empty())
            .map(|t| t.strip_prefix("kiro: ").unwrap_or(t).to_string())
            .unwrap_or_else(|| "Kiro session".into())
    };
    Some(SessionInfo {
        resume_cmd: vec!["kiro-cli".into(), "--resume-id".into(), id.clone()],
        session_id: id,
        title,
        status: "unknown",
        last_active_at: if updated > 0.0 { updated } else { a.started_at },
    })
}

fn history_lookup(a: &Agent) -> Option<SessionInfo> {
    resolve_session(a).or_else(|| kiroish(&a.app).then(|| kiro_session(a)).flatten())
}

fn fallback_session(a: &Agent) -> SessionInfo {
    let title = history_lookup(a)
        .map(|s| s.title)
        .filter(|t| !t.is_empty())
        .or_else(|| a.rex.as_ref().map(|r| r.block.title.clone()).filter(|t| !t.is_empty()))
        .unwrap_or_else(|| a.app_name.clone());
    let last = a
        .rex
        .as_ref()
        .and_then(|r| r.block.app_updated_at.as_deref())
        .and_then(parse_iso_ms)
        .filter(|t| *t > 0.0)
        .unwrap_or(a.started_at);
    SessionInfo {
        session_id: String::new(),
        title,
        status: "unknown",
        last_active_at: last,
        resume_cmd: vec![],
    }
}

fn history_info(a: &Agent, prev: Option<&SessionInfo>) -> SessionInfo {
    history_lookup(a).or_else(|| prev.cloned()).unwrap_or_else(|| fallback_session(a))
}

fn helper_cmd(cmd: &str) -> bool {
    let c = cmd.to_ascii_lowercase();
    c.contains(" usage")
        || c.ends_with(" usage")
        || c.contains("/usage")
        || c.contains(" acp")
        || c.contains(" --help")
        || c.contains(" --version")
        || c.contains("opencode api")
        || c.contains("grok usage")
}

fn tracked_run(a: &Agent) -> bool {
    a.kind != "service" && a.kind != "runtime" && !helper_cmd(&a.cmd)
}

#[derive(Clone)]
struct LiveMemo {
    agent: Agent,
    session: SessionInfo,
}

fn live_memo() -> MutexGuard<'static, HashMap<String, LiveMemo>> {
    static M: OnceLock<Mutex<HashMap<String, LiveMemo>>> = OnceLock::new();
    M.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn recorded_keys() -> MutexGuard<'static, HashSet<String>> {
    static R: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    R.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn mark_recorded(key: &str) {
    recorded_keys().insert(key.to_string());
}

fn already_recorded(key: &str) -> bool {
    recorded_keys().contains(key)
}

fn trigger_verb(trigger: &str) -> &'static str {
    match trigger {
        "auto" => "Auto-closed",
        "manual" => "Closed",
        "kill" => "Force-killed",
        "block" => "Closed with its Rex block",
        "exit" => "Stopped",
        _ => "Stopped",
    }
}

fn make_entry(a: &Agent, s: &SessionInfo, trigger: &str) -> HistoryEntry {
    let where_label = agent_where(a);
    HistoryEntry {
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
        pid: Some(a.pid),
        where_label: Some(where_label),
        rex_block_id: a.rex.as_ref().map(|r| r.block.block_id.clone()),
        rex_block_title: a.rex.as_ref().map(|r| r.block.title.clone()).filter(|t| !t.is_empty()),
        rex_window_label: a.rex.as_ref().map(|r| r.block.window_label.clone()).filter(|t| !t.is_empty()),
        host: a.host.clone(),
        block_closed: None,
    }
}

fn save_run(a: &Agent, s: &SessionInfo, trigger: &str) -> Option<HistoryEntry> {
    if !tracked_run(a) || already_recorded(&a.key) {
        return None;
    }
    mark_recorded(&a.key);
    let entry = make_entry(a, s, trigger);
    {
        let mut st = store();
        st.history.insert(0, entry.clone());
        save_history_entry(&entry);
    }
    let where_label = entry.where_label.clone().unwrap_or_default();
    say_event(LogLine {
        at: now_ms(),
        text: format!(
            "{} {} \"{}\" ({where_label}), freed about {} MB",
            trigger_verb(trigger),
            a.app_name,
            s.title,
            (a.pss_kb as f64 / 1024.0).round()
        ),
        kind: Some(if trigger == "auto" { "auto-close".into() } else { trigger.into() }),
        title: Some(s.title.clone()),
        app_name: Some(a.app_name.clone()),
        cwd: Some(a.cwd.clone()),
        where_label: Some(where_label),
        history_id: Some(entry.id.clone()),
    });
    Some(entry)
}

/// Remember live agents and write History for any that disappeared
/// (cancelled in T3, Ctrl-C, `/exit`, or a Stop that raced the sampler).
pub fn observe_agents(agents: &[Agent]) {
    let live: HashSet<String> = agents.iter().map(|a| a.key.clone()).collect();
    let gone: Vec<LiveMemo> = {
        let mut memo = live_memo();
        for a in agents.iter().filter(|a| tracked_run(a)) {
            let prev = memo.get(&a.key).map(|m| m.session.clone());
            memo.insert(a.key.clone(), LiveMemo { agent: a.clone(), session: history_info(a, prev.as_ref()) });
        }
        let keys: Vec<String> = memo.keys().filter(|k| !live.contains(*k)).cloned().collect();
        keys.into_iter().filter_map(|k| memo.remove(&k)).collect()
    };
    for m in gone {
        let _ = save_run(&m.agent, &m.session, "exit");
        recorded_keys().remove(&m.agent.key);
    }
}

/// Record a History entry for a manual Stop, Force kill, or Rex block close.
pub fn record_stop(a: &Agent, trigger: &str) {
    if !tracked_run(a) {
        return;
    }
    let prev = live_memo().get(&a.key).map(|m| m.session.clone());
    let session = history_info(a, prev.as_ref());
    let _ = save_run(a, &session, trigger);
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
    if already_recorded(&a.key) {
        return Err("already closing".into());
    }
    // 1. Record first, so the history survives even if closing goes wrong.
    let where_label = agent_where(a);
    let mut entry = HistoryEntry {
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
        pid: Some(a.pid),
        where_label: Some(where_label.clone()),
        rex_block_id: a.rex.as_ref().map(|r| r.block.block_id.clone()),
        rex_block_title: a.rex.as_ref().map(|r| r.block.title.clone()).filter(|t| !t.is_empty()),
        rex_window_label: a.rex.as_ref().map(|r| r.block.window_label.clone()).filter(|t| !t.is_empty()),
        host: a.host.clone(),
        block_closed: None,
    };
    {
        mark_recorded(&a.key);
        let mut st = store();
        // Keep every close. A later resume updates this row; closing again adds a new one.
        st.history.insert(0, entry.clone());
        save_history_entry(&entry);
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
    let mut block_closed = None;
    if let Some(r) = &a.rex {
        if config().close_block {
            if let Some(shell) = r.block.shell_pid {
                sleep(Duration::from_millis(300));
                deps.rescan();
                if deps.children(shell).is_empty() {
                    // Blocks opened by Resume close on their own when the agent exits, so "not found" is fine.
                    match rex::close_block(&r.block.session_id, &r.block.block_id) {
                        Ok(_) => block_closed = Some(true),
                        Err(e) => {
                            static NOT_FOUND: OnceLock<regex::Regex> = OnceLock::new();
                            if NOT_FOUND.get_or_init(|| regex::Regex::new(r"(?i)not.?found").unwrap()).is_match(&e) {
                                block_closed = Some(true);
                            } else {
                                block_closed = Some(false);
                                say(format!("Couldn't close Rex block: {e}"));
                            }
                        }
                    }
                } else {
                    block_closed = Some(false);
                }
            }
        }
    }
    if block_closed.is_some() {
        entry.block_closed = block_closed;
        let mut st = store();
        if let Some(h) = st.history.iter_mut().find(|h| h.id == entry.id) {
            h.block_closed = block_closed;
        }
        save_history_entry(&entry);
    }
    let verb = if trigger == "auto" { "Auto-closed" } else { "Closed" };
    say_event(LogLine {
        at: now_ms(),
        text: format!(
            "{verb} {} \"{}\" ({where_label}), idle since {}, freed about {} MB",
            a.app_name,
            s.title,
            local_time_string(s.last_active_at),
            (a.pss_kb as f64 / 1024.0).round()
        ),
        kind: Some(if trigger == "auto" { "auto-close".into() } else { "close".into() }),
        title: Some(s.title.clone()),
        app_name: Some(a.app_name.clone()),
        cwd: Some(a.cwd.clone()),
        where_label: Some(where_label),
        history_id: Some(entry.id.clone()),
    });
    Ok(entry)
}

pub fn resume(id: &str) -> Result<(HistoryEntry, Option<String>), String> {
    let entry = load_history(&db()).into_iter().find(|h| h.id == id).ok_or("No such history entry")?;
    if entry.resume_cmd.is_empty() {
        return Err("This History entry has no resume command.".into());
    }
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
        let mut updated = entry.clone();
        updated.status = "resumed".into();
        updated.resumed_at = Some(now_ms());
        save_history_entry(&updated);
        let mut st = store();
        if let Some(e) = st.history.iter_mut().find(|h| h.id == id) {
            *e = updated.clone();
        } else {
            st.history.insert(0, updated.clone());
        }
        updated
    };
    say_event(LogLine {
        at: now_ms(),
        text: format!(
            "Resumed {} \"{}\"{}",
            updated.app_name,
            updated.title,
            if in_session.is_some() { format!(" in {}", updated.rex_session_label.as_deref().unwrap_or("")) } else { String::new() }
        ),
        kind: Some("resume".into()),
        title: Some(updated.title.clone()),
        app_name: Some(updated.app_name.clone()),
        cwd: Some(updated.cwd.clone()),
        where_label: updated.where_label.clone().or_else(|| updated.rex_session_label.clone()),
        history_id: Some(updated.id.clone()),
    });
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
    if let Err(e) = db().execute("DELETE FROM history WHERE id = ?1", [id]) {
        eprintln!("[hibernate] couldn't remove history entry: {e}");
    }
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
                let where_label = agent_where(&a);
                let title = p.title.clone().unwrap_or_default();
                say_event(LogLine {
                    at: now_ms(),
                    text: format!(
                        "[dry run] Would close {} \"{}\" ({where_label}, {}), idle since {}",
                        a.app_name,
                        title,
                        a.cwd,
                        local_time_string(p.last_active_at.unwrap_or(0.0))
                    ),
                    kind: Some("dry-run".into()),
                    title: Some(title),
                    app_name: Some(a.app_name.clone()),
                    cwd: Some(a.cwd.clone()),
                    where_label: Some(where_label),
                    history_id: None,
                });
            }
            continue;
        }
        if let Err(e) = hibernate(&a, "auto", deps) {
            say_event(LogLine {
                at: now_ms(),
                text: format!("Couldn't close {} \"{}\" pid {}: {e}", a.app_name, p.title.clone().unwrap_or_default(), a.pid),
                kind: Some("error".into()),
                title: p.title,
                app_name: Some(a.app_name.clone()),
                cwd: Some(a.cwd.clone()),
                where_label: Some(agent_where(&a)),
                history_id: None,
            });
        }
    }
}

/// A minimal agent whose tree is just `pid`.
#[cfg(test)]
pub fn test_agent(pid: i32) -> Agent {
    Agent {
        key: format!("{pid}:1"),
        pid,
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
        history: vec![crate::agents::HistPoint { t: 0.0, mem: 0, cpu: 1.0 }],
        growth_kb_per_min: None,
        tree_pids: vec![pid],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::HistPoint;

    fn agent() -> Agent {
        test_agent(1)
    }

    fn session(status: &'static str, last: f64) -> SessionInfo {
        SessionInfo { session_id: "s".into(), title: "t".into(), status, last_active_at: last, resume_cmd: vec![] }
    }

    #[test]
    fn plans() {
        let a = agent();
        let cfg = Config { enabled: true, ..Config::default() };
        assert_eq!(plan_with(&a, None, &cfg).state, "blocked");
        assert_eq!(plan_with(&a, Some(&session("busy", 0.0)), &cfg).state, "blocked");
        assert_eq!(plan_with(&a, Some(&session("idle", 0.0)), &cfg).state, "eligible");
        assert_eq!(plan_with(&a, Some(&session("idle", now_ms())), &cfg).state, "waiting");
        let kept = Config { keep_alive: vec!["s".into()], ..cfg.clone() };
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
        assert!(!c.enabled && c.close_block && !c.dry_run && c.idle_hours == 2.0);
        let on: Config = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(on.enabled, "a saved choice survives an upgrade");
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
        assert!(back[0].get("pid").is_none());
    }

    #[test]
    fn sqlite_keeps_close_history_and_log() {
        let path = std::env::temp_dir().join(format!("rex-monitor-test-{}.db", std::process::id()));
        let _ = fs::remove_file(&path);
        let conn = open_db(&path).unwrap();
        let entry = HistoryEntry {
            id: "h1".into(),
            app: "claude-code".into(),
            app_name: "Claude Code".into(),
            session_id: "sess".into(),
            title: "Email extension UI".into(),
            cwd: "/home/user/code/myproject".into(),
            rex_session_id: Some("sid".into()),
            rex_session_label: Some("myproject".into()),
            rex_window_index: Some(2),
            started_at: 1.0,
            last_active_at: 2.0,
            hibernated_at: 3.0,
            mem_kb: 90_000,
            proc_count: 4,
            resume_cmd: vec!["claude".into(), "--resume".into(), "sess".into()],
            trigger: "auto".into(),
            status: "hibernated".into(),
            resumed_at: None,
            pid: Some(42),
            where_label: Some("myproject › W2".into()),
            rex_block_id: Some("blk".into()),
            rex_block_title: Some("Email extension UI".into()),
            rex_window_label: None,
            host: None,
            block_closed: Some(true),
        };
        insert_history(&conn, &entry).unwrap();
        insert_log(
            &conn,
            &LogLine {
                at: 3.0,
                text: "Auto-closed Claude Code".into(),
                kind: Some("auto-close".into()),
                title: Some(entry.title.clone()),
                app_name: Some(entry.app_name.clone()),
                cwd: Some(entry.cwd.clone()),
                where_label: entry.where_label.clone(),
                history_id: Some(entry.id.clone()),
            },
        );
        let rows = load_history(&conn);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Email extension UI");
        assert_eq!(rows[0].where_label.as_deref(), Some("myproject › W2"));
        assert_eq!(rows[0].pid, Some(42));
        assert_eq!(rows[0].block_closed, Some(true));
        assert_eq!(rows[0].resume_cmd, vec!["claude", "--resume", "sess"]);
        let log = load_log(&conn, 10);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].title.as_deref(), Some("Email extension UI"));
        assert_eq!(log[0].where_label.as_deref(), Some("myproject › W2"));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("db-wal"));
        let _ = fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn cwd_match_and_stop_entry_without_session() {
        assert!(cwd_matches("/home/u/proj", "/home/u/proj"));
        assert!(cwd_matches("/home/u/proj/src", "/home/u/proj"));
        assert!(!cwd_matches("/home/u/other", "/home/u/proj"));
        let mut a = agent();
        a.app_name = "Kiro CLI".into();
        a.cwd = "/tmp".into();
        a.pss_kb = 2048;
        let s = fallback_session(&a);
        assert!(s.resume_cmd.is_empty());
        assert_eq!(s.title, "Kiro CLI");
        let e = make_entry(&a, &s, "stop");
        assert_eq!(e.trigger, "stop");
        assert_eq!(e.status, "hibernated");
        assert_eq!(e.pid, Some(1));
        assert!(e.resume_cmd.is_empty());
        assert_eq!(trigger_verb("exit"), "Stopped");
        assert_eq!(trigger_verb("kill"), "Force-killed");
    }

    #[test]
    fn service_and_runtime_are_not_history_runs() {
        let mut a = agent();
        a.kind = "service";
        assert!(!tracked_run(&a));
        a.kind = "runtime";
        assert!(!tracked_run(&a));
        a.kind = "agent";
        a.cmd = "kiro-cli".into();
        assert!(tracked_run(&a));
        a.cmd = "agy usage --json".into();
        assert!(!tracked_run(&a));
        a.cmd = "kiro-cli acp --agent-engine=v3".into();
        assert!(!tracked_run(&a));
    }
}
