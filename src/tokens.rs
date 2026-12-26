// Token use for running agents, plus the plan limits those agents draw from.
use crate::agents::Agent;
use crate::hibernate;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TokenUse {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
    pub total: i64,
    pub model: Option<String>,
    pub cost: Option<f64>,
    pub session_id: Option<String>,
    pub source: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LimitBar {
    pub id: String,
    pub label: String,
    pub percent: f64,
    pub resets_at: Option<String>,
    pub severity: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PlanLimit {
    pub app: String,
    pub app_name: String,
    pub plan: String,
    pub detail: Option<String>,
    pub bars: Vec<LimitBar>,
    pub fetched_at: Option<f64>,
    pub note: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AgentTokens {
    pub key: String,
    pub pid: i32,
    pub app: String,
    pub app_name: String,
    pub title: String,
    pub cwd: String,
    pub tokens: Option<TokenUse>,
    pub note: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub at: f64,
    pub plans: Vec<PlanLimit>,
    pub agents: Vec<AgentTokens>,
    pub notices: Vec<HomeNotice>,
}

/// Homepage card: refill time when a meter is heavily used, or remaining
/// weekly tokens when that weekly meter still has plenty left.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HomeNotice {
    pub app: String,
    pub app_name: String,
    pub plan: String,
    pub bar_id: String,
    pub label: String,
    pub percent: f64,
    pub percent_left: f64,
    pub resets_at: Option<String>,
    pub kind: String,
    pub severity: String,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn report(agents: &[Agent]) -> Report {
    let mut grok_sessions = grok_sessions();
    let mut used = HashSet::new();
    let mut rows = Vec::new();
    for a in agents.iter().filter(|a| a.kind != "service") {
        let title = agent_title(a);
        let (tokens, note) = match a.app.as_str() {
            "claude-code" => claude_tokens(a),
            "opencode" => opencode_tokens(a),
            "grok" => grok_tokens(a, &title, &grok_sessions, &mut used),
            _ => (None, Some("No token record is stored for this agent.".into())),
        };
        rows.push(AgentTokens {
            key: a.key.clone(),
            pid: a.pid,
            app: a.app.clone(),
            app_name: a.app_name.clone(),
            title,
            cwd: a.cwd.clone(),
            tokens,
            note,
        });
    }
    grok_sessions.clear();
    let plans = vec![claude_plan(), grok_plan(), opencode_plan()];
    let notices = homepage_notices(&plans);
    Report { at: crate::util::now_ms(), plans, agents: rows, notices }
}

const HIGH_USE_PERCENT: f64 = 70.0;
const WEEKLY_LEFT_PERCENT: f64 = 60.0;

fn is_weekly(bar: &LimitBar) -> bool {
    let id = bar.id.to_ascii_lowercase();
    let label = bar.label.to_ascii_lowercase();
    id.contains("weekly") || label.contains("weekly")
}

fn homepage_notices(plans: &[PlanLimit]) -> Vec<HomeNotice> {
    let mut out = Vec::new();
    for plan in plans {
        let weekly_all_hot = plan.bars.iter().any(|b| b.id == "weekly_all" && b.percent >= HIGH_USE_PERCENT);
        for bar in &plan.bars {
            let left = (100.0 - bar.percent).max(0.0);
            let kind = if bar.percent >= HIGH_USE_PERCENT {
                if bar.id == "weekly_scoped" && weekly_all_hot {
                    continue;
                }
                "refill"
            } else if is_weekly(bar) && left + f64::EPSILON >= WEEKLY_LEFT_PERCENT {
                "weekly"
            } else {
                continue;
            };
            out.push(HomeNotice {
                app: plan.app.clone(),
                app_name: plan.app_name.clone(),
                plan: plan.plan.clone(),
                bar_id: bar.id.clone(),
                label: bar.label.clone(),
                percent: bar.percent,
                percent_left: left,
                resets_at: bar.resets_at.clone(),
                kind: kind.into(),
                severity: bar.severity.clone(),
            });
        }
    }
    out.sort_by(|a, b| {
        let rank = |n: &HomeNotice| if n.kind == "refill" { 0 } else { 1 };
        rank(a).cmp(&rank(b)).then(b.percent.partial_cmp(&a.percent).unwrap_or(std::cmp::Ordering::Equal))
    });
    out
}

fn agent_title(a: &Agent) -> String {
    hibernate::resolve_session(a)
        .map(|s| s.title)
        .filter(|t| !t.is_empty())
        .or_else(|| a.rex.as_ref().map(|r| r.block.title.clone()).filter(|t| !t.is_empty()))
        .unwrap_or_else(|| a.app_name.clone())
}

// ------------------------------------------------------------------ Claude

fn claude_config() -> Option<Value> {
    let mut best: Option<(f64, Value)> = None;
    for path in [home().join(".claude").join(".claude.json"), home().join(".claude.json")] {
        let Ok(txt) = fs::read_to_string(&path) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
        let at = v.pointer("/cachedUsageUtilization/fetchedAtMs").and_then(Value::as_f64).unwrap_or(0.0);
        if best.as_ref().is_none_or(|(prev, _)| at >= *prev) {
            best = Some((at, v));
        }
    }
    best.map(|(_, v)| v)
}

fn claude_plan() -> PlanLimit {
    let Some(cfg) = claude_config() else {
        return PlanLimit {
            app: "claude-code".into(),
            app_name: "Claude Code".into(),
            plan: "Unknown".into(),
            detail: None,
            bars: vec![],
            fetched_at: None,
            note: Some("Claude Code has not saved a usage reading on this computer yet.".into()),
        };
    };
    let tier = cfg.pointer("/oauthAccount/organizationRateLimitTier").and_then(Value::as_str).unwrap_or("");
    let org = cfg.pointer("/oauthAccount/organizationType").and_then(Value::as_str).unwrap_or("");
    let plan = plan_name(tier, org);
    let util = cfg.get("cachedUsageUtilization");
    let fetched = util.and_then(|u| u.get("fetchedAtMs")).and_then(Value::as_f64);
    let mut bars = Vec::new();
    if let Some(limits) = util.and_then(|u| u.pointer("/utilization/limits")).and_then(Value::as_array) {
        for lim in limits {
            let kind = lim.get("kind").and_then(Value::as_str).unwrap_or("limit");
            let scope = lim.pointer("/scope/model/display_name").and_then(Value::as_str);
            let label = match (kind, scope) {
                ("session", _) => "5-hour session".into(),
                ("weekly_all", _) => "Weekly".into(),
                ("weekly_scoped", Some(name)) => format!("Weekly {name}"),
                (other, Some(name)) => format!("{other} {name}"),
                (other, None) => other.replace('_', " "),
            };
            bars.push(LimitBar {
                id: kind.into(),
                label,
                percent: lim.get("percent").and_then(Value::as_f64).unwrap_or(0.0),
                resets_at: lim.get("resets_at").and_then(Value::as_str).map(String::from),
                severity: lim.get("severity").and_then(Value::as_str).unwrap_or("normal").into(),
            });
        }
    }
    let extra = util.and_then(|u| u.pointer("/utilization/extra_usage/is_enabled")).and_then(Value::as_bool);
    PlanLimit {
        app: "claude-code".into(),
        app_name: "Claude Code".into(),
        plan,
        detail: extra.map(|on| if on { "Extra usage is on".into() } else { "Extra usage is off".into() }),
        bars,
        fetched_at: fetched,
        note: if util.is_none() { Some("No saved Claude usage reading.".into()) } else { None },
    }
}

fn plan_name(tier: &str, org: &str) -> String {
    let raw = if !tier.is_empty() { tier } else { org };
    match raw {
        "default_claude_max_5x" => "Claude Max 5x".into(),
        "default_claude_max_20x" => "Claude Max 20x".into(),
        "default_claude_pro" | "claude_pro" => "Claude Pro".into(),
        "claude_max" => "Claude Max".into(),
        "" => "Claude".into(),
        other => other.replace('_', " "),
    }
}

fn claude_tokens(a: &Agent) -> (Option<TokenUse>, Option<String>) {
    let Some(session) = hibernate::resolve_session(a) else {
        return (None, Some("Can't match this Claude Code process to a session.".into()));
    };
    let Some(path) = find_claude_transcript(&session.session_id) else {
        return (None, Some("No transcript found for this session.".into()));
    };
    match cached_claude_sum(&path) {
        Some(mut t) => {
            t.session_id = Some(session.session_id);
            t.source = "transcript".into();
            (Some(t), None)
        }
        None => (None, Some("Couldn't read this session's transcript.".into())),
    }
}

fn find_claude_transcript(session_id: &str) -> Option<PathBuf> {
    let root = home().join(".claude").join("projects");
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path().join(format!("{session_id}.jsonl"));
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

struct FileCache {
    mtime: u64,
    len: u64,
    tokens: TokenUse,
}

fn cached_claude_sum(path: &Path) -> Option<TokenUse> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, FileCache>>> = OnceLock::new();
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let len = meta.len();
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = cache.get(path) {
        if hit.mtime == mtime && hit.len == len {
            return Some(hit.tokens.clone());
        }
    }
    let tokens = sum_claude_transcript(path)?;
    cache.insert(path.to_path_buf(), FileCache { mtime, len, tokens: tokens.clone() });
    Some(tokens)
}

fn sum_claude_transcript(path: &Path) -> Option<TokenUse> {
    let file = fs::File::open(path).ok()?;
    let mut seen = HashSet::new();
    let mut tokens = TokenUse { source: "transcript".into(), ..TokenUse::default() };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(msg) = v.get("message") else { continue };
        let Some(usage) = msg.get("usage") else { continue };
        if let Some(id) = msg.get("id").and_then(Value::as_str) {
            if !seen.insert(id.to_string()) {
                continue;
            }
        }
        if tokens.model.is_none() {
            tokens.model = msg.get("model").and_then(Value::as_str).map(String::from);
        }
        tokens.input += usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
        tokens.output += usage.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
        tokens.cache_read += usage.get("cache_read_input_tokens").and_then(Value::as_i64).unwrap_or(0);
        tokens.cache_write += usage.get("cache_creation_input_tokens").and_then(Value::as_i64).unwrap_or(0);
        tokens.reasoning += usage.pointer("/output_tokens_details/thinking_tokens").and_then(Value::as_i64).unwrap_or(0);
    }
    tokens.total = tokens.input + tokens.output + tokens.cache_read + tokens.cache_write;
    Some(tokens)
}

// ------------------------------------------------------------------ opencode

fn opencode_tokens(a: &Agent) -> (Option<TokenUse>, Option<String>) {
    let Some(session) = hibernate::resolve_session(a) else {
        return (None, Some("Can't match this opencode process to a session.".into()));
    };
    let path = home().join(".local/share/opencode/opencode.db");
    let Ok(db) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else {
        return (None, Some("Couldn't open the opencode database.".into()));
    };
    let sql = "select model, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write
               from session_v2 where id = ?1
               union all
               select model, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write
               from session where id = ?1
               limit 1";
    let row = db.query_row(sql, [&session.session_id], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<f64>>(1)?,
            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            r.get::<_, Option<i64>>(3)?.unwrap_or(0),
            r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            r.get::<_, Option<i64>>(5)?.unwrap_or(0),
            r.get::<_, Option<i64>>(6)?.unwrap_or(0),
        ))
    });
    match row {
        Ok((model, cost, input, output, reasoning, cache_read, cache_write)) => {
            let model = model.and_then(|m| serde_json::from_str::<Value>(&m).ok().and_then(|v| v.get("id").and_then(Value::as_str).map(String::from)).or(Some(m)));
            let tokens = TokenUse {
                input,
                output,
                cache_read,
                cache_write,
                reasoning,
                total: input + output + cache_read + cache_write,
                model,
                cost,
                session_id: Some(session.session_id),
                source: "opencode".into(),
            };
            (Some(tokens), None)
        }
        Err(_) => (None, Some("No token totals stored for this opencode session.".into())),
    }
}

// ------------------------------------------------------------------ Grok

struct GrokSession {
    id: String,
    title: String,
    cwd: String,
    updated: f64,
}

fn grok_sessions() -> Vec<GrokSession> {
    let root = home().join(".grok/agent-host/sessions");
    let Ok(entries) = fs::read_dir(root) else { return vec![] };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let meta = entry.path().join("meta.json");
        let Ok(txt) = fs::read_to_string(meta) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
        if v.get("isArchived").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let cwd = v
            .get("workspacePaths")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(GrokSession {
            id: v.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string(),
            title: v.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
            cwd,
            updated: v.get("updatedAtMs").and_then(Value::as_f64).unwrap_or(0.0),
        });
    }
    out
}

fn grok_tokens(a: &Agent, title: &str, sessions: &[GrokSession], used: &mut HashSet<String>) -> (Option<TokenUse>, Option<String>) {
    let shown = title.trim_end_matches(" - grok").trim();
    let mut best: Option<(&GrokSession, i32)> = None;
    for s in sessions {
        if used.contains(&s.id) || s.id.is_empty() {
            continue;
        }
        let cwd_ok = !s.cwd.is_empty() && (a.cwd == s.cwd || a.cwd.starts_with(&s.cwd) || s.cwd.starts_with(&a.cwd));
        if !cwd_ok {
            continue;
        }
        let score = title_score(shown, &s.title) + if a.cwd == s.cwd { 2 } else { 0 };
        if score <= 0 {
            continue;
        }
        if best.is_none_or(|(_, prev)| score > prev || (score == prev && s.updated > best.unwrap().0.updated)) {
            best = Some((s, score));
        }
    }
    let Some((session, _)) = best else {
        return (None, Some("Can't match this Grok process to a saved session.".into()));
    };
    used.insert(session.id.clone());
    let path = home().join(".grok/agent-host/sessions").join(&session.id).join("usage.json");
    let Ok(txt) = fs::read_to_string(path) else {
        return (None, Some("This Grok session has no usage file yet.".into()));
    };
    let Ok(v) = serde_json::from_str::<Value>(&txt) else {
        return (None, Some("Couldn't read this Grok session's usage.".into()));
    };
    let s = v.get("session").cloned().unwrap_or(Value::Null);
    let n = |k: &str| s.get(k).and_then(Value::as_i64).unwrap_or(0);
    let tokens = TokenUse {
        input: n("inputTokens"),
        output: n("outputTokens"),
        cache_read: n("cachedReadTokens"),
        cache_write: n("cacheCreationTokens"),
        reasoning: n("reasoningTokens"),
        total: n("totalTokens"),
        model: s.get("primaryModelId").and_then(Value::as_str).map(String::from),
        cost: None,
        session_id: Some(session.id.clone()),
        source: "grok".into(),
    };
    (Some(tokens), None)
}

fn title_score(shown: &str, stored: &str) -> i32 {
    if stored.is_empty() || shown.is_empty() {
        return 0;
    }
    let shown_l = shown.trim_end_matches(" - grok").trim().to_lowercase();
    let stored_l = stored.to_lowercase();
    let shown_trim = shown_l.trim_end_matches('…').trim();
    if shown_l == stored_l {
        5
    } else if stored_l.len() >= 12 && (shown_l.contains(&stored_l) || stored_l.contains(shown_trim) && shown_trim.len() >= 12) {
        4
    } else if shown_trim.len() >= 12 && stored_l.starts_with(shown_trim) {
        3
    } else {
        0
    }
}

fn grok_plan() -> PlanLimit {
    static CACHE: OnceLock<Mutex<Option<(Instant, PlanLimit)>>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, plan)) = cache.as_ref() {
        if at.elapsed() < Duration::from_secs(60) {
            return plan.clone();
        }
    }
    let plan = fetch_grok_plan();
    *cache = Some((Instant::now(), plan.clone()));
    plan
}

fn fetch_grok_plan() -> PlanLimit {
    let mut cmd = Command::new("grok");
    cmd.args(["usage", "--json"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = match cmd.output() {
        Ok(o) if o.status.success() => o.stdout,
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            return PlanLimit {
                app: "grok".into(),
                app_name: "Grok".into(),
                plan: "Unknown".into(),
                detail: None,
                bars: vec![],
                fetched_at: Some(crate::util::now_ms()),
                note: Some(format!("Couldn't read the Grok plan limit: {}", err.trim().chars().take(180).collect::<String>())),
            };
        }
        Err(e) => {
            return PlanLimit {
                app: "grok".into(),
                app_name: "Grok".into(),
                plan: "Unknown".into(),
                detail: None,
                bars: vec![],
                fetched_at: None,
                note: Some(format!("Couldn't run grok usage: {e}")),
            };
        }
    };
    let Ok(v) = serde_json::from_slice::<Value>(&output) else {
        return PlanLimit {
            app: "grok".into(),
            app_name: "Grok".into(),
            plan: "Unknown".into(),
            detail: None,
            bars: vec![],
            fetched_at: Some(crate::util::now_ms()),
            note: Some("Grok usage did not return JSON.".into()),
        };
    };
    let plan = v.get("plan").and_then(Value::as_str).unwrap_or("Grok").to_string();
    let period = v.get("period").and_then(Value::as_str).unwrap_or("plan");
    let percent = v.get("usedPercent").and_then(Value::as_f64).unwrap_or(0.0);
    let resets = v.get("resetsAt").and_then(Value::as_str).map(String::from);
    let payg = v.pointer("/payAsYouGo/mode").and_then(Value::as_str).map(|m| format!("Pay as you go: {m}"));
    let severity = if percent >= 90.0 {
        "critical"
    } else if percent >= 75.0 {
        "warning"
    } else {
        "normal"
    };
    PlanLimit {
        app: "grok".into(),
        app_name: "Grok".into(),
        plan,
        detail: payg,
        bars: vec![LimitBar {
            id: period.into(),
            label: format!("{} limit", capitalize(period)),
            percent,
            resets_at: resets,
            severity: severity.into(),
        }],
        fetched_at: Some(crate::util::now_ms()),
        note: v.get("partialFailure").and_then(Value::as_str).map(String::from),
    }
}

// ------------------------------------------------------------------ opencode plan

fn opencode_plan() -> PlanLimit {
    static CACHE: OnceLock<Mutex<Option<(Instant, PlanLimit)>>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, plan)) = cache.as_ref() {
        if at.elapsed() < Duration::from_secs(60) {
            return plan.clone();
        }
    }
    let plan = fetch_opencode_plan();
    *cache = Some((Instant::now(), plan.clone()));
    plan
}

fn fetch_opencode_plan() -> PlanLimit {
    let spend = opencode_spend_7d();
    match run_timed("opencode", &["api", "get", "/api/experimental/usage/limits"], 8) {
        Ok(output) => match parse_json_output(&output) {
            Some(v) => plan_from_opencode(&v, spend),
            None => PlanLimit {
                app: "opencode".into(),
                app_name: "OpenCode".into(),
                plan: "Unknown".into(),
                detail: spend_detail(spend),
                bars: vec![],
                fetched_at: Some(crate::util::now_ms()),
                note: Some("OpenCode usage limits did not return JSON.".into()),
            },
        },
        Err(err) => PlanLimit {
            app: "opencode".into(),
            app_name: "OpenCode".into(),
            plan: "Unknown".into(),
            detail: spend_detail(spend),
            bars: vec![],
            fetched_at: Some(crate::util::now_ms()),
            note: Some(format!("Couldn't read OpenCode usage limits: {err}")),
        },
    }
}

fn plan_from_opencode(v: &Value, spend: Option<(i64, f64)>) -> PlanLimit {
    let data = v.get("data").unwrap_or(v);
    if data.is_null() {
        return PlanLimit {
            app: "opencode".into(),
            app_name: "OpenCode".into(),
            plan: "Signed out".into(),
            detail: spend_detail(spend),
            bars: vec![],
            fetched_at: Some(crate::util::now_ms()),
            note: Some("OpenCode is not signed in to a Console workspace on this computer.".into()),
        };
    }
    let workspace = data.pointer("/workspace/name").and_then(Value::as_str).unwrap_or("").trim();
    let mut bars = Vec::new();
    let mut plan = "Console".to_string();
    if let Some(go) = data.get("go").filter(|g| !g.is_null()) {
        plan = "Go".into();
        for (id, label) in [("rolling", "5-hour"), ("weekly", "Weekly"), ("monthly", "Monthly")] {
            if let Some(meter) = go.get(id) {
                bars.push(meter_bar(id, label, meter));
            }
        }
    }
    if let Some(allowances) = data.get("allowances").and_then(Value::as_array) {
        for allowance in allowances {
            let name = allowance
                .get("plan")
                .or_else(|| allowance.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("Allowance");
            if allowance.get("providerID").and_then(Value::as_str) == Some("opencode-go") {
                plan = name.to_string();
            }
            if let Some(windows) = allowance.get("windows").and_then(Value::as_array) {
                for window in windows {
                    let id = window.get("id").and_then(Value::as_str).unwrap_or("window");
                    let label = window.get("name").and_then(Value::as_str).unwrap_or(id);
                    bars.push(meter_bar(id, &format!("{name} {label}"), window));
                }
            }
        }
    }
    if let Some(budgets) = data.get("budgets").and_then(Value::as_array) {
        for budget in budgets {
            let limit = budget.get("limit").and_then(Value::as_f64).unwrap_or(0.0);
            let spent = budget.get("spent").and_then(Value::as_f64).unwrap_or(0.0);
            let left = (limit - spent).max(0.0);
            let percent = if limit > 0.0 { (spent / limit) * 100.0 } else { 0.0 };
            let id = budget.get("id").and_then(Value::as_str).unwrap_or("budget");
            bars.push(LimitBar {
                id: id.into(),
                label: format!("Budget ${left:.2} left of ${limit:.2}"),
                percent,
                resets_at: budget.get("resetsAt").and_then(reset_iso),
                severity: severity_for(percent, false),
            });
        }
    }
    let mut detail = Vec::new();
    if !workspace.is_empty() {
        detail.push(format!("Workspace {workspace}"));
    }
    if let Some(text) = spend_detail(spend) {
        detail.push(text);
    }
    let note = if bars.is_empty() {
        Some("OpenCode publishes Go allowances and Console budgets to the local app. This workspace has neither right now. The prepaid credit balance and the free-model quota are on the Console Billing page.".into())
    } else {
        Some("These meters are the Go allowance and Console budgets OpenCode publishes locally. The prepaid credit balance is on the Console Billing page.".into())
    };
    PlanLimit {
        app: "opencode".into(),
        app_name: "OpenCode".into(),
        plan,
        detail: if detail.is_empty() { None } else { Some(detail.join(" · ")) },
        bars,
        fetched_at: Some(crate::util::now_ms()),
        note,
    }
}

fn meter_bar(id: &str, label: &str, meter: &Value) -> LimitBar {
    let percent = meter.get("percent").and_then(Value::as_f64).unwrap_or(0.0);
    let limited = meter.get("limited").and_then(Value::as_bool).unwrap_or(false) || meter.get("status").and_then(Value::as_str) == Some("rate-limited");
    LimitBar {
        id: id.into(),
        label: label.into(),
        percent,
        resets_at: meter.get("resetsAt").and_then(reset_iso),
        severity: severity_for(percent, limited),
    }
}

fn severity_for(percent: f64, limited: bool) -> String {
    if limited || percent >= 90.0 {
        "critical".into()
    } else if percent >= 75.0 {
        "warning".into()
    } else {
        "normal".into()
    }
}

fn reset_iso(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    v.as_f64().and_then(iso_utc_ms)
}

fn spend_detail(spend: Option<(i64, f64)>) -> Option<String> {
    spend.map(|(sessions, cost)| format!("Last 7 days on this computer: ${cost:.2} across {sessions} sessions"))
}

fn opencode_spend_7d() -> Option<(i64, f64)> {
    let path = home().join(".local/share/opencode/opencode.db");
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let since = crate::util::now_ms() - 7.0 * 86_400_000.0;
    let v2 = db
        .query_row(
            "select count(*), coalesce(sum(cost), 0) from session_v2 where time_updated >= ?1",
            [since],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
        )
        .unwrap_or((0, 0.0));
    let legacy = db
        .query_row(
            "select count(*), coalesce(sum(cost), 0) from session where time_updated >= ?1 and id not in (select id from session_v2)",
            [since],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
        )
        .unwrap_or((0, 0.0));
    Some((v2.0 + legacy.0, v2.1 + legacy.1))
}

fn run_timed(bin: &str, args: &[&str], secs: u64) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new("timeout");
    cmd.arg(secs.to_string()).arg(bin).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    match cmd.output() {
        Ok(o) if o.status.success() => Ok(o.stdout),
        Ok(o) if o.status.code() == Some(124) => Err(format!("{bin} timed out")),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let msg = err.trim().chars().take(180).collect::<String>();
            Err(if msg.is_empty() { format!("{bin} exited with {}", o.status) } else { msg })
        }
        Err(e) => Err(format!("Couldn't run {bin}: {e}")),
    }
}

fn parse_json_output(output: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(output);
    let start = text.find('{')?;
    serde_json::from_str(&text[start..]).ok()
}

fn iso_utc_ms(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms <= 0.0 {
        return None;
    }
    let ms = ms.round() as i64;
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let h = tod / 3600;
    let mi = (tod % 3600) / 60;
    let s = tod % 60;
    Some(format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z"))
}

/// Days since 1970-01-01 to a civil UTC date. Howard Hinnant's algorithm.
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_claude_usage_once_per_message() {
        let path = std::env::temp_dir().join(format!("rex-tokens-{}.jsonl", std::process::id()));
        fs::write(
            &path,
            concat!(
                "{\"message\":{\"id\":\"m1\",\"model\":\"claude-opus\",\"usage\":{\"input_tokens\":10,\"output_tokens\":4,\"cache_read_input_tokens\":6,\"cache_creation_input_tokens\":2}}}\n",
                "{\"message\":{\"id\":\"m1\",\"model\":\"claude-opus\",\"usage\":{\"input_tokens\":10,\"output_tokens\":4,\"cache_read_input_tokens\":6,\"cache_creation_input_tokens\":2}}}\n",
                "{\"message\":{\"id\":\"m2\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n",
            ),
        )
        .unwrap();
        let t = sum_claude_transcript(&path).unwrap();
        assert_eq!(t.input, 11);
        assert_eq!(t.output, 5);
        assert_eq!(t.cache_read, 6);
        assert_eq!(t.cache_write, 2);
        assert_eq!(t.total, 24);
        assert_eq!(t.model.as_deref(), Some("claude-opus"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn plan_names_and_titles() {
        assert_eq!(plan_name("default_claude_max_5x", "claude_max"), "Claude Max 5x");
        assert_eq!(title_score("Why leftover code remains uncommitted - grok", "Why leftover code remains uncommitted"), 5);
        assert!(title_score("how can i host down this backend in thi… - grok", "how can i host down this backend in this aplify") >= 3);
        assert_eq!(title_score("unrelated", "something else"), 0);
    }

    #[test]
    fn reads_opencode_go_and_budgets() {
        let v: Value = serde_json::from_str(
            r#"{
              "data": {
                "workspace": { "id": "org_1", "name": "Personal", "usageURL": "https://example.test" },
                "go": {
                  "rolling": { "percent": 30, "limited": false, "resetsAt": 1700000000000 },
                  "weekly": { "percent": 100, "limited": true, "resetsAt": 1700000000000 },
                  "monthly": { "percent": 50, "limited": false, "resetsAt": 1700000000000 }
                },
                "budgets": [
                  { "id": "b1", "limit": 20, "spent": 5, "resetsAt": 1700000000000 }
                ]
              }
            }"#,
        )
        .unwrap();
        let plan = plan_from_opencode(&v, Some((3, 1.5)));
        assert_eq!(plan.plan, "Go");
        assert_eq!(plan.bars.len(), 4);
        assert_eq!(plan.bars[0].label, "5-hour");
        assert_eq!(plan.bars[0].percent, 30.0);
        assert_eq!(plan.bars[0].resets_at.as_deref(), Some("2023-11-14T22:13:20.000Z"));
        assert_eq!(plan.bars[1].severity, "critical");
        assert_eq!(plan.bars[3].label, "Budget $15.00 left of $20.00");
        assert_eq!(plan.bars[3].percent, 25.0);
        assert!(plan.detail.as_deref().unwrap().contains("Workspace Personal"));
        assert!(plan.detail.as_deref().unwrap().contains("$1.50"));
    }

    #[test]
    fn opencode_console_without_meters() {
        let v: Value = serde_json::from_str(
            r#"{ "data": { "workspace": { "id": "org_1", "name": "Personal", "usageURL": "https://example.test" }, "budgets": [] } }"#,
        )
        .unwrap();
        let plan = plan_from_opencode(&v, None);
        assert_eq!(plan.plan, "Console");
        assert!(plan.bars.is_empty());
        assert!(plan.note.as_deref().unwrap().contains("Console Billing"));
    }

    fn bar(id: &str, label: &str, percent: f64, resets: Option<&str>) -> LimitBar {
        LimitBar {
            id: id.into(),
            label: label.into(),
            percent,
            resets_at: resets.map(String::from),
            severity: if percent >= 90.0 { "critical".into() } else if percent >= 75.0 { "warning".into() } else { "normal".into() },
        }
    }

    fn plan(app: &str, name: &str, bars: Vec<LimitBar>) -> PlanLimit {
        PlanLimit {
            app: app.into(),
            app_name: name.into(),
            plan: "Test".into(),
            detail: None,
            bars,
            fetched_at: None,
            note: None,
        }
    }

    #[test]
    fn homepage_shows_refill_when_usage_is_high() {
        let plans = vec![plan(
            "claude-code",
            "Claude Code",
            vec![
                bar("session", "5-hour session", 76.0, Some("2026-12-26T20:00:00Z")),
                bar("weekly_all", "Weekly", 40.0, Some("2026-12-27T23:00:00Z")),
                bar("weekly_scoped", "Weekly Fable", 82.0, Some("2026-12-27T23:00:00Z")),
            ],
        )];
        let notices = homepage_notices(&plans);
        assert_eq!(notices.len(), 3);
        assert_eq!(notices[0].kind, "refill");
        assert_eq!(notices[0].bar_id, "weekly_scoped");
        assert_eq!(notices[0].resets_at.as_deref(), Some("2026-12-27T23:00:00Z"));
        assert_eq!(notices[1].bar_id, "session");
        assert_eq!(notices[2].kind, "weekly");
        assert_eq!(notices[2].percent_left, 60.0);
    }

    #[test]
    fn homepage_hides_quiet_meters_and_duplicate_weekly() {
        let plans = vec![
            plan(
                "claude-code",
                "Claude Code",
                vec![
                    bar("session", "5-hour session", 20.0, None),
                    bar("weekly_all", "Weekly", 100.0, Some("2026-12-27T23:00:00Z")),
                    bar("weekly_scoped", "Weekly Fable", 100.0, Some("2026-12-27T23:00:00Z")),
                ],
            ),
            plan("grok", "Grok", vec![bar("weekly", "Weekly limit", 18.5, Some("2027-01-01T10:07:31Z"))]),
            plan("opencode", "OpenCode", vec![bar("rolling", "5-hour", 30.0, Some("2026-12-26T20:00:00Z"))]),
        ];
        let notices = homepage_notices(&plans);
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].app, "claude-code");
        assert_eq!(notices[0].kind, "refill");
        assert_eq!(notices[0].bar_id, "weekly_all");
        assert_eq!(notices[1].app, "grok");
        assert_eq!(notices[1].kind, "weekly");
        assert!(notices[1].percent_left > 80.0);
    }
}
