// Rex integration: talks to the Rex server through the `rex` CLI (`rex api call`).
use crate::util::{last_chars, now_ms, random, vi64, vstr, vstr_nonempty};
use serde::Serialize;
use serde_json::Value;
use std::io::Read;
use std::process::{Command, Stdio};
use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub fn rex_bin() -> &'static str {
    static B: OnceLock<String> = OnceLock::new();
    B.get_or_init(|| std::env::var("REX_BIN").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "rex".into()))
}

/// Optional: `-S <host label/address>`.
pub fn rex_server() -> &'static str {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| std::env::var("REX_SERVER").unwrap_or_default())
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct RexBlock {
    pub session_id: String,
    pub session_label: String,
    pub window_id: String,
    pub window_index: i64, // 1-based position in session
    pub window_label: String,
    pub block_id: String,
    pub block_label: String,
    pub title: String,
    pub shell_pid: Option<i32>,
    pub foreground_pid: Option<i32>,
    pub foreground_name: String,
    pub cwd: String,
    // From program_status (agents like Claude Code / opencode report this to Rex)
    pub app: Option<String>,
    pub app_state: Option<String>, // working | idle | done | ...
    pub app_msg: Option<String>,
    pub app_updated_at: Option<String>,
    pub app_pid: Option<i32>,
}

#[derive(Clone, Debug)]
pub struct RexSnapshot {
    pub ok: bool,
    pub error: Option<String>,
    pub blocks: Vec<RexBlock>,
    pub at: f64,
}

pub type Result<T> = std::result::Result<T, String>;

fn rex(args: &[String], timeout: Duration) -> Result<String> {
    let mut cmd = Command::new(rex_bin());
    cmd.arg("--autostart=false");
    if !rex_server().is_empty() {
        cmd.args(["-S", rex_server()]);
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't run {}: {e}", rex_bin()))?;
    // Drain both pipes on their own threads so a chatty child can't block on a full pipe.
    let drain = |r: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out_t = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err_t = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let out = out_t.join().unwrap_or_default();
    let err = err_t.join().unwrap_or_default();
    match status {
        Some(st) if st.success() => Ok(out),
        Some(st) => Err(if err.trim().is_empty() {
            format!("rex exited {}", st.code().map(|c| c.to_string()).unwrap_or_else(|| "by signal".into()))
        } else {
            err.trim().to_string()
        }),
        None => Err(if err.trim().is_empty() { "rex timed out".into() } else { err.trim().to_string() }),
    }
}

pub fn api(method: &str, args: Option<&Value>, session: Option<&str>) -> Result<Value> {
    let mut a: Vec<String> = vec!["api".into(), "call".into()];
    if let Some(s) = session {
        a.extend(["-s".into(), s.into()]);
    }
    a.push(method.into());
    if let Some(v) = args {
        a.push(v.to_string());
    }
    let out = rex(&a, Duration::from_secs(5))?;
    serde_json::from_str(&out).map_err(|e| format!("bad JSON from rex: {e}"))
}

/// Each `rex` process needs tens of MB while it runs, and the first poll has ~3 calls per block.
/// Starting them all at once peaked at about 1 GB, so polling runs at most this many together.
const MAX_POLLS: usize = 4;

static POLLS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct PollSlot;

impl PollSlot {
    fn acquire() -> Self {
        let mut n = POLLS.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= MAX_POLLS {
            n = POLLS.1.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
        PollSlot
    }
}

impl Drop for PollSlot {
    fn drop(&mut self) {
        *POLLS.0.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        POLLS.1.notify_one();
    }
}

fn block_method(session_id: &str, block_id: &str, method: &str) -> Option<Value> {
    let _slot = PollSlot::acquire();
    api("block.method", Some(&serde_json::json!({ "block_id": block_id, "method": method })), Some(session_id)).ok()
}

// ---- polling
//
// Every `rex` CLI call is a process start (~30 ms CPU). Asking every block for its
// process, status and title every 4s costs about a full core with ~30 blocks, so:
//  - `process` (the shell pid) is cached per block: refreshed every 60s, or at once if the shell exited;
//  - `program_status` + `title` are polled every round only for "hot" blocks (ones holding an agent,
//    or that have reported a status); other blocks are checked every ~30s.

const PROCESS_TTL_MS: f64 = 60_000.0;
const COLD_TTL_MS: f64 = 30_000.0;

#[derive(Default, Clone)]
struct Cached {
    process: Option<Value>,
    process_at: f64,
    status: Option<Value>,
    title: Option<Value>,
    polled_at: f64,
    jitter: f64,
}

fn cache() -> &'static Mutex<HashMap<String, Cached>> {
    static C: OnceLock<Mutex<HashMap<String, Cached>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

fn has_records(status: &Option<Value>) -> bool {
    status.as_ref().and_then(|s| s.get("records")).and_then(Value::as_array).is_some_and(|r| !r.is_empty())
}

/// `hot`: block IDs that currently hold an agent (their status is refreshed every call).
pub fn snapshot(hot: &HashSet<String>) -> RexSnapshot {
    match try_snapshot(hot) {
        Ok(blocks) => RexSnapshot { ok: true, error: None, blocks, at: now_ms() },
        Err(e) => RexSnapshot { ok: false, error: Some(e), blocks: vec![], at: now_ms() },
    }
}

fn try_snapshot(hot: &HashSet<String>) -> Result<Vec<RexBlock>> {
    let list = api("session.list", None, None)?;
    let sessions = list.get("sessions").and_then(Value::as_array).ok_or("session.list: no sessions field")?;
    let prev = cache().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let now = now_ms();
    // One thread per session, and per block within it, like Promise.all in the original.
    let per_session: Vec<Vec<(RexBlock, String, Cached)>> = thread::scope(|sc| {
        let hs: Vec<_> = sessions
            .iter()
            .map(|s| {
                let prev = &prev;
                sc.spawn(move || {
                    let sid = vstr(s, "session_id").unwrap_or_default();
                    let Ok(view) = api("session.view", None, Some(sid)) else { return vec![] };
                    let mut targets = vec![];
                    for (wi, w) in view.get("windows").and_then(Value::as_array).into_iter().flatten().enumerate() {
                        for layer in w.get("layers").and_then(Value::as_array).into_iter().flatten() {
                            for b in layer.get("blocks").and_then(Value::as_array).into_iter().flatten() {
                                if vstr(b, "creator_name") == Some("com.superlogical.terminal") {
                                    targets.push((w, wi, b));
                                }
                            }
                        }
                    }
                    thread::scope(|sc2| {
                        let hs: Vec<_> = targets
                            .into_iter()
                            .map(|(w, wi, b)| {
                                sc2.spawn(move || {
                                    let bid = vstr(b, "block_id").unwrap_or_default().to_string();
                                    let c = refresh_block(sid, &bid, prev.get(&bid).cloned(), hot.contains(&bid), now);
                                    (load_block(s, w, wi, b, &c), bid, c)
                                })
                            })
                            .collect();
                        hs.into_iter().filter_map(|h| h.join().ok()).collect()
                    })
                })
            })
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let mut next = HashMap::new();
    let mut blocks = vec![];
    for (block, bid, c) in per_session.into_iter().flatten() {
        next.insert(bid, c);
        blocks.push(block);
    }
    *cache().lock().unwrap_or_else(|e| e.into_inner()) = next; // drops blocks that are gone
    Ok(blocks)
}

/// Fetch whatever is due for one block; everything else comes from the cache.
fn refresh_block(sid: &str, bid: &str, prev: Option<Cached>, hot: bool, now: f64) -> Cached {
    let mut c = prev.unwrap_or_else(|| Cached { jitter: random() * 5000.0, ..Default::default() });
    let shell_gone = c
        .process
        .as_ref()
        .and_then(|p| p.get("child"))
        .and_then(|ch| vi64(ch, "pid"))
        .is_some_and(|pid| !std::path::Path::new(&format!("/proc/{pid}")).exists());
    let need_process = c.process.is_none() || shell_gone || now - c.process_at > PROCESS_TTL_MS;
    let need_status = hot || has_records(&c.status) || c.polled_at == 0.0 || now - c.polled_at > COLD_TTL_MS + c.jitter;
    thread::scope(|sc| {
        let p = need_process.then(|| sc.spawn(|| block_method(sid, bid, "process")));
        let st = need_status.then(|| sc.spawn(|| block_method(sid, bid, "program_status")));
        let t = need_status.then(|| sc.spawn(|| block_method(sid, bid, "title")));
        if let Some(h) = p {
            c.process = h.join().ok().flatten();
            c.process_at = now;
        }
        if let (Some(st), Some(t)) = (st, t) {
            c.status = st.join().ok().flatten();
            c.title = t.join().ok().flatten();
            c.polled_at = now;
        }
    });
    c
}

fn load_block(s: &Value, w: &Value, wi: usize, b: &Value, c: &Cached) -> RexBlock {
    let sid = vstr(s, "session_id").unwrap_or_default();
    let bid = vstr(b, "block_id").unwrap_or_default();
    let (proc, status, title) = (&c.process, &c.status, &c.title);
    // Most recently updated status record wins.
    let rec = status.as_ref().and_then(|s| s.get("records")).and_then(Value::as_array).and_then(|recs| {
        recs.iter().max_by(|x, y| {
            let k = |r: &Value| r.get("updated_at").map(crate::util::js_string).unwrap_or_else(|| "undefined".into());
            k(x).cmp(&k(y))
        })
    });
    let pget = |k: &str| proc.as_ref().and_then(|p| p.get(k));
    let opt_s = |k: &str| rec.and_then(|r| vstr(r, k)).map(String::from);
    RexBlock {
        session_id: sid.to_string(),
        session_label: vstr_nonempty(s, "label").map(String::from).unwrap_or_else(|| last_chars(sid, 6)),
        window_id: vstr(w, "window_id").unwrap_or_default().to_string(),
        window_index: wi as i64 + 1,
        window_label: vstr(w, "label").unwrap_or_default().to_string(),
        block_id: bid.to_string(),
        block_label: vstr(b, "label").unwrap_or_default().to_string(),
        title: title.as_ref().and_then(|t| vstr(t, "title")).unwrap_or_default().to_string(),
        shell_pid: pget("child").and_then(|c| vi64(c, "pid")).map(|x| x as i32),
        foreground_pid: pget("foreground").and_then(|c| vi64(c, "pid")).map(|x| x as i32),
        foreground_name: pget("foreground").and_then(|c| vstr(c, "name")).unwrap_or_default().to_string(),
        cwd: pget("foreground")
            .and_then(|c| vstr(c, "cwd"))
            .or_else(|| pget("child").and_then(|c| vstr(c, "cwd")))
            .unwrap_or_default()
            .to_string(),
        app: opt_s("effective_app").or_else(|| opt_s("app")),
        app_state: opt_s("state"),
        app_msg: opt_s("msg"),
        app_updated_at: opt_s("updated_at"),
        app_pid: rec.and_then(|r| r.get("owner")).and_then(|o| vi64(o, "pid")).map(|x| x as i32),
    }
}

pub fn capture(session_id: &str, block_id: &str, lines: usize) -> Result<String> {
    let args = ["capture", "-s", session_id, "-b", block_id, "--trim"].map(String::from);
    let out = rex(&args, Duration::from_secs(8))?;
    let all: Vec<&str> = out.split('\n').collect();
    Ok(all[all.len().saturating_sub(lines)..].join("\n"))
}

pub fn focus_block(session_id: &str, block_id: &str) -> Result<Value> {
    api("session.focus_block", Some(&serde_json::json!({ "block_id": block_id })), Some(session_id))
}

pub fn close_block(session_id: &str, block_id: &str) -> Result<Value> {
    api("block.close", Some(&serde_json::json!({ "block_id": block_id })), Some(session_id))
}

/// Start a command in a new Rex window (used to resume a hibernated agent).
pub fn run(cmd: &[String], session: Option<&str>, cwd: &str, label: Option<&str>) -> Result<Option<Value>> {
    let mut a: Vec<String> = ["run", "--json", "--interactive", "-c", cwd].map(String::from).to_vec();
    if let Some(s) = session {
        a.extend(["-s".into(), s.into()]);
    }
    if let Some(l) = label.filter(|l| !l.is_empty()) {
        a.extend(["--label".into(), l.into()]);
    }
    a.push("--".into());
    a.extend(cmd.iter().cloned());
    let out = rex(&a, Duration::from_secs(15))?;
    Ok(serde_json::from_str(&out).ok())
}
