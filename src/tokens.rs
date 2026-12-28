// Token use for running agents, plus the plan limits those agents draw from.
use crate::agents::Agent;
use crate::{hibernate, procs, util};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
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
    let agy_sessions = antigravity_sessions();
    let copilot_sessions = copilot_sessions();
    let kiro_sessions = kiro_sessions();
    let mut used = HashSet::new();
    let mut agy_used = HashSet::new();
    let mut copilot_used = HashSet::new();
    let mut kiro_used = HashSet::new();
    let mut rows = Vec::new();
    let mut codex_limit = None;
    for a in agents.iter().filter(|a| a.kind != "service") {
        let title = agent_title(a);
        let (tokens, note) = match a.app.as_str() {
            "claude-code" => claude_tokens(a),
            "codex" => codex_tokens(a, &mut codex_limit),
            "opencode" => opencode_tokens(a),
            "grok" => grok_tokens(a, &title, &grok_sessions, &mut used),
            "antigravity" => antigravity_tokens(a, &agy_sessions, &mut agy_used),
            "copilot" => copilot_tokens(a, &copilot_sessions, &mut copilot_used),
            "kiro" => kiro_tokens(a, &kiro_sessions, &mut kiro_used),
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
    let mut plans = vec![claude_plan(), grok_plan(), opencode_plan(), antigravity_plan(), copilot_plan(), kiro_plan()];
    if rows.iter().any(|a| a.app == "codex") {
        plans.push(codex_plan(codex_limit, util::now_ms()));
    }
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

// ------------------------------------------------------------------ Codex

#[derive(Clone, Default)]
struct CodexRollout {
    tokens: Option<TokenUse>,
    limit: Option<(f64, Value)>,
}

fn codex_tokens(a: &Agent, latest_limit: &mut Option<(f64, Value)>) -> (Option<TokenUse>, Option<String>) {
    let mut paths = HashSet::new();
    // The npm launcher is a wrapper around a native child. Follow the actual open
    // session files from Codex processes in this tree, without guessing by project.
    for pid in &a.tree_pids {
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let Ok(exe) = fs::read_link(proc.join("exe")) else { continue };
        if !matches!(exe.file_name().and_then(|n| n.to_str()), Some("codex" | "codex (deleted)")) {
            continue;
        }
        let Ok(fds) = fs::read_dir(proc.join("fd")) else { continue };
        paths.extend(fds.flatten().filter_map(|fd| {
            let path = fs::read_link(fd.path()).ok()?;
            let name = path.file_name()?.to_str()?;
            (path.is_absolute() && name.starts_with("rollout-") && name.ends_with(".jsonl")).then_some(path)
        }));
    }
    if !procs::is_alive(a.pid, a.start_ticks) {
        paths.clear();
    }
    let mut rollouts: Vec<_> = paths.iter().filter_map(|path| cached_codex_rollout(path)).collect();
    for rollout in &rollouts {
        if let Some((at, limit)) = &rollout.limit {
            if latest_limit.as_ref().is_none_or(|(best, _)| at > best) {
                *latest_limit = Some((*at, limit.clone()));
            }
        }
    }
    match rollouts.len() {
        0 => (None, Some("No open Codex session log was found.".into())),
        1 => match rollouts.pop().and_then(|rollout| rollout.tokens) {
            Some(tokens) => (Some(tokens), None),
            None => (None, Some("This Codex session has no token totals yet.".into())),
        },
        _ => (None, Some("This Codex process has multiple open sessions.".into())),
    }
}

fn cached_codex_rollout(path: &Path) -> Option<CodexRollout> {
    type Cache = HashMap<PathBuf, (std::time::SystemTime, u64, Option<CodexRollout>)>;
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let (modified, len) = (meta.modified().ok()?, meta.len());
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some((mtime, size, rollout)) = cache.get(path) {
        if (*mtime, *size) == (modified, len) {
            return rollout.clone();
        }
    }
    let rollout = read_codex_rollout(BufReader::new(fs::File::open(path).ok()?));
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (modified, len, rollout.clone()));
    rollout
}

fn read_codex_rollout(reader: impl BufRead) -> Option<CodexRollout> {
    let mut rollout = CodexRollout::default();
    let mut session_id = None;
    let mut model = None;
    for line in reader.lines().map_while(Result::ok) {
        if !["\"session_meta\"", "\"turn_context\"", "\"token_count\""].iter().any(|marker| line.contains(marker)) {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
        let payload = &event["payload"];
        match event["type"].as_str() {
            Some("session_meta") => {
                let source = &payload["source"];
                if source.get("subagent").is_some() || source.as_str() == Some("subagent") {
                    return None;
                }
                session_id = payload["id"].as_str().or_else(|| payload["session_id"].as_str()).map(String::from);
            }
            Some("turn_context") => model = payload["model"].as_str().map(String::from),
            Some("event_msg") if payload["type"] == "token_count" => {
                let limit = &payload["rate_limits"];
                if limit.is_object() && matches!(limit["limit_id"].as_str(), None | Some("codex")) {
                    if let Some(at) = event["timestamp"].as_str().and_then(util::parse_iso_ms) {
                        rollout.limit = Some((at, limit.clone()));
                    }
                }
                if let Some(usage) = payload.pointer("/info/total_token_usage") {
                    let count = |key: &str| usage[key].as_i64().unwrap_or(0).max(0);
                    let input = count("input_tokens");
                    let cache_read = count("cached_input_tokens").min(input);
                    let cache_write = count("cache_write_input_tokens").min(input - cache_read);
                    let total = count("total_tokens");
                    if total > 0 {
                        rollout.tokens = Some(TokenUse {
                            input: input - cache_read - cache_write,
                            output: count("output_tokens"),
                            cache_read,
                            cache_write,
                            reasoning: count("reasoning_output_tokens"),
                            total,
                            model: model.clone(),
                            session_id: session_id.clone(),
                            source: "codex rollout".into(),
                            ..TokenUse::default()
                        });
                    }
                }
            }
            _ => {}
        }
    }
    session_id.map(|_| rollout)
}

fn codex_plan(limit: Option<(f64, Value)>, now: f64) -> PlanLimit {
    let unavailable = || missing_plan("codex", "Codex", "No current limit reading in the open Codex session logs.".into());
    let Some((at, limit)) = limit else { return unavailable() };
    let bars: Vec<_> = ["primary", "secondary"].into_iter().filter_map(|id| {
        let window = &limit[id];
        let percent = window["used_percent"].as_f64()?.clamp(0.0, 100.0);
        let reset = window["resets_at"].as_f64()? * 1000.0;
        if reset <= now {
            return None;
        }
        let label = match window["window_minutes"].as_i64() {
            Some(300) => "5-hour session".into(),
            Some(10080) => "Weekly".into(),
            Some(minutes) if minutes > 0 && minutes % 60 == 0 => format!("{}-hour window", minutes / 60),
            Some(minutes) if minutes > 0 => format!("{minutes}-minute window"),
            _ => capitalize(id),
        };
        Some(LimitBar {
            id: id.into(),
            label,
            percent,
            resets_at: iso_utc_ms(reset),
            severity: severity_for(percent, false),
        })
    }).collect();
    if bars.is_empty() {
        return unavailable();
    }
    PlanLimit {
        app: "codex".into(),
        app_name: "Codex".into(),
        plan: limit["plan_type"].as_str().map(capitalize).unwrap_or_else(|| "Codex".into()),
        detail: None,
        bars,
        fetched_at: Some(at),
        note: None,
    }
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
    static CACHE: OnceLock<PlanCache> = OnceLock::new();
    cached_plan("grok", "Grok", CACHE.get_or_init(PlanCache::new), fetch_grok_plan)
}

fn fetch_grok_plan() -> PlanLimit {
    let output = match run_timed("grok", &["usage", "--json"], 8) {
        Ok(o) => o,
        Err(err) => {
            return PlanLimit {
                app: "grok".into(),
                app_name: "Grok".into(),
                plan: "Unknown".into(),
                detail: None,
                bars: vec![],
                fetched_at: Some(crate::util::now_ms()),
                note: Some(format!("Couldn't read the Grok plan limit: {err}")),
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
    static CACHE: OnceLock<PlanCache> = OnceLock::new();
    cached_plan("opencode", "OpenCode", CACHE.get_or_init(PlanCache::new), fetch_opencode_plan)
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

fn json_f64(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_i64().map(|n| n as f64)).or_else(|| v.as_u64().map(|n| n as f64))
}

struct PlanCache {
    slot: Mutex<PlanSlot>,
}

struct PlanSlot {
    plan: Option<PlanLimit>,
    at: Option<Instant>,
    refreshing: bool,
}

impl PlanCache {
    const fn new() -> Self {
        PlanCache { slot: Mutex::new(PlanSlot { plan: None, at: None, refreshing: false }) }
    }
}

/// Return the last plan reading immediately. When it is missing or older than
/// a minute, refresh it on a background thread, so a slow CLI probe (gh, kiro,
/// opencode, ...) never blocks the dashboard.
fn cached_plan(app: &str, app_name: &str, cache: &'static PlanCache, fetch: fn() -> PlanLimit) -> PlanLimit {
    let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = slot.at.is_some_and(|at| at.elapsed() < Duration::from_secs(60));
    if !fresh && !slot.refreshing {
        slot.refreshing = true;
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(fetch));
            let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.refreshing = false;
            if let Ok(plan) = result {
                slot.plan = Some(plan);
                slot.at = Some(Instant::now());
            }
        });
    }
    match &slot.plan {
        Some(plan) => plan.clone(),
        None => PlanLimit {
            app: app.into(),
            app_name: app_name.into(),
            plan: "Checking…".into(),
            detail: None,
            bars: vec![],
            fetched_at: None,
            note: Some("Reading plan limits…".into()),
        },
    }
}

fn missing_plan(app: &str, app_name: &str, note: String) -> PlanLimit {
    PlanLimit {
        app: app.into(),
        app_name: app_name.into(),
        plan: "Unknown".into(),
        detail: None,
        bars: vec![],
        fetched_at: Some(crate::util::now_ms()),
        note: Some(note),
    }
}

fn usable_reset(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.starts_with("1970-01-01") {
        None
    } else {
        Some(s.to_string())
    }
}

// ------------------------------------------------------------------ Antigravity

struct AgySession {
    id: String,
    cwd: String,
    updated: u64,
    tokens: Option<TokenUse>,
}

fn antigravity_plan() -> PlanLimit {
    static CACHE: OnceLock<PlanCache> = OnceLock::new();
    cached_plan("antigravity", "Antigravity", CACHE.get_or_init(PlanCache::new), fetch_antigravity_plan)
}

fn fetch_antigravity_plan() -> PlanLimit {
    match run_timed("agy", &["usage", "--json"], 12) {
        Ok(output) => match parse_json_output(&output) {
            Some(v) => plan_from_agy(&v),
            None => missing_plan("antigravity", "Antigravity", "Antigravity usage did not return JSON.".into()),
        },
        Err(err) => missing_plan("antigravity", "Antigravity", format!("Couldn't read Antigravity usage: {err}")),
    }
}

fn plan_from_agy(v: &Value) -> PlanLimit {
    let status = v.get("status").and_then(Value::as_str).unwrap_or("SUCCESS");
    if status != "SUCCESS" {
        let msg = v.get("response").and_then(Value::as_str).unwrap_or(status);
        return missing_plan("antigravity", "Antigravity", format!("Antigravity usage failed: {msg}"));
    }
    let data = v.pointer("/command/data").unwrap_or(v);
    let mut bars = Vec::new();
    if let Some(groups) = data.get("groups").and_then(Value::as_array) {
        for group in groups {
            let gname = group.get("name").and_then(Value::as_str).unwrap_or("Models");
            let Some(buckets) = group.get("buckets").and_then(Value::as_array) else { continue };
            for bucket in buckets {
                if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let remaining = bucket.get("remaining_fraction").and_then(json_f64).unwrap_or(1.0).clamp(0.0, 1.0);
                let percent = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
                let window = bucket.get("window").and_then(Value::as_str).unwrap_or("limit");
                let id = bucket.get("id").and_then(Value::as_str).unwrap_or(window);
                let window_label = match window {
                    "weekly" => "weekly",
                    "5h" => "5-hour",
                    other => other,
                };
                bars.push(LimitBar {
                    id: id.into(),
                    label: format!("{gname} {window_label}"),
                    percent,
                    resets_at: usable_reset(bucket.get("reset_time").and_then(Value::as_str)),
                    severity: severity_for(percent, remaining <= 0.0),
                });
            }
        }
    }
    let left = bars.iter().map(|b| format!("{} {:.0}% left", b.label, (100.0 - b.percent).max(0.0))).collect::<Vec<_>>();
    PlanLimit {
        app: "antigravity".into(),
        app_name: "Antigravity".into(),
        plan: "Antigravity".into(),
        detail: if left.is_empty() { None } else { Some(left.join(" · ")) },
        bars,
        fetched_at: Some(crate::util::now_ms()),
        note: if left.is_empty() {
            Some("Antigravity did not return a quota reading. Sign in with agy login, or check Google AI Studio if this account uses a Gemini API key.".into())
        } else {
            None
        },
    }
}

fn antigravity_sessions() -> Vec<AgySession> {
    let root = home().join(".gemini/antigravity-cli/conversations");
    let Ok(entries) = fs::read_dir(root) else { return vec![] };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("db") {
            continue;
        }
        let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
        if id.is_empty() {
            continue;
        }
        let updated = fs::metadata(&path).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
        let (cwd, tokens) = read_agy_conversation(&path);
        out.push(AgySession { id, cwd, updated, tokens });
    }
    out
}

fn antigravity_tokens(a: &Agent, sessions: &[AgySession], used: &mut HashSet<String>) -> (Option<TokenUse>, Option<String>) {
    let mut best: Option<&AgySession> = None;
    for s in sessions {
        if used.contains(&s.id) || s.cwd.is_empty() {
            continue;
        }
        let cwd_ok = a.cwd == s.cwd || a.cwd.starts_with(&s.cwd) || s.cwd.starts_with(&a.cwd);
        if !cwd_ok {
            continue;
        }
        if best.is_none_or(|prev| s.updated > prev.updated || (s.updated == prev.updated && a.cwd == s.cwd && a.cwd != prev.cwd)) {
            best = Some(s);
        }
    }
    let Some(session) = best else {
        return (None, Some("Can't match this Antigravity process to a saved conversation.".into()));
    };
    used.insert(session.id.clone());
    match &session.tokens {
        Some(t) => (Some(t.clone()), None),
        None => (None, Some("This Antigravity conversation has no token totals yet.".into())),
    }
}

fn read_agy_conversation(path: &Path) -> (String, Option<TokenUse>) {
    let Ok(db) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else {
        return (String::new(), None);
    };
    let cwd = db
        .query_row("select data from trajectory_metadata_blob where id = 'main'", [], |r| r.get::<_, Vec<u8>>(0))
        .ok()
        .and_then(|blob| file_uri_path(&blob))
        .unwrap_or_default();
    let Ok(mut stmt) = db.prepare("select data from gen_metadata order by idx") else {
        return (cwd, None);
    };
    let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0));
    let Ok(rows) = rows else { return (cwd, None) };
    let mut tokens = TokenUse { source: "antigravity".into(), session_id: path.file_stem().and_then(|s| s.to_str()).map(String::from), ..TokenUse::default() };
    let mut any = false;
    for row in rows.flatten() {
        if let Some((input, output, model)) = agy_gen_usage(&row) {
            tokens.input += input;
            tokens.output += output;
            if tokens.model.is_none() {
                tokens.model = model;
            }
            any = true;
        }
    }
    tokens.total = tokens.input + tokens.output + tokens.cache_read + tokens.cache_write;
    (cwd, any.then_some(tokens))
}

fn file_uri_path(blob: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(blob);
    let start = text.find("file://")?;
    let rest = &text[start + 7..];
    let mut path = String::new();
    let chars: Vec<char> = rest.chars().collect();
    for (i, c) in chars.iter().copied().enumerate() {
        let ok = c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ' ' | '+' | '@');
        if !ok {
            break;
        }
        if c == '.' {
            let next = chars.get(i + 1).copied();
            let rest_after: String = chars[i + 1..].iter().collect();
            if next == Some('%') || rest_after.starts_with("file:") {
                break;
            }
        }
        path.push(c);
    }
    let path = path.trim().trim_end_matches('.').to_string();
    if path.is_empty() {
        None
    } else {
        Some(path)
    }
}

fn agy_gen_usage(blob: &[u8]) -> Option<(i64, i64, Option<String>)> {
    let nested = pb_bytes(blob, 1)?;
    let usage = pb_bytes(&nested, 4)?;
    let input = pb_varint(&usage, 2)? as i64;
    let output = pb_varint(&usage, 3).or_else(|| pb_varint(&usage, 10)).unwrap_or(0) as i64;
    let model = pb_bytes(&nested, 19).and_then(|b| String::from_utf8(b).ok()).filter(|s| !s.is_empty());
    Some((input, output, model))
}

enum PbVal {
    Varint(u64),
    Bytes(Vec<u8>),
}

fn pb_fields(buf: &[u8]) -> Vec<(u32, PbVal)> {
    let mut i = 0;
    let mut out = Vec::new();
    while i < buf.len() {
        let Some((key, next)) = pb_varint_at(buf, i) else { break };
        i = next;
        let field = (key >> 3) as u32;
        let wire = key & 7;
        if field == 0 {
            break;
        }
        match wire {
            0 => {
                let Some((val, next)) = pb_varint_at(buf, i) else { break };
                i = next;
                out.push((field, PbVal::Varint(val)));
            }
            1 => {
                if i + 8 > buf.len() {
                    break;
                }
                i += 8;
            }
            2 => {
                let Some((len, next)) = pb_varint_at(buf, i) else { break };
                i = next;
                let len = len as usize;
                if i + len > buf.len() {
                    break;
                }
                out.push((field, PbVal::Bytes(buf[i..i + len].to_vec())));
                i += len;
            }
            5 => {
                if i + 4 > buf.len() {
                    break;
                }
                i += 4;
            }
            _ => break,
        }
    }
    out
}

fn pb_varint_at(buf: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut n = 0u64;
    let mut shift = 0;
    while i < buf.len() {
        let b = buf[i];
        i += 1;
        n |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Some((n, i));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

fn pb_varint(buf: &[u8], field: u32) -> Option<u64> {
    pb_fields(buf).into_iter().find_map(|(f, v)| match v {
        PbVal::Varint(n) if f == field => Some(n),
        _ => None,
    })
}

fn pb_bytes(buf: &[u8], field: u32) -> Option<Vec<u8>> {
    pb_fields(buf).into_iter().find_map(|(f, v)| match v {
        PbVal::Bytes(b) if f == field => Some(b),
        _ => None,
    })
}

// ------------------------------------------------------------------ GitHub Copilot

struct CopilotSession {
    id: String,
    cwd: String,
    updated: String,
    events: PathBuf,
}

fn copilot_plan() -> PlanLimit {
    static CACHE: OnceLock<PlanCache> = OnceLock::new();
    cached_plan("copilot", "GitHub Copilot", CACHE.get_or_init(PlanCache::new), fetch_copilot_plan)
}

fn fetch_copilot_plan() -> PlanLimit {
    match run_timed("gh", &["api", "copilot_internal/user"], 8) {
        Ok(output) => match parse_json_output(&output) {
            Some(v) => plan_from_copilot(&v),
            None => missing_plan("copilot", "GitHub Copilot", "GitHub Copilot quota did not return JSON.".into()),
        },
        Err(err) => missing_plan("copilot", "GitHub Copilot", format!("Couldn't read GitHub Copilot quota: {err}")),
    }
}

fn plan_from_copilot(v: &Value) -> PlanLimit {
    let plan_id = v.get("copilot_plan").and_then(Value::as_str).unwrap_or("");
    let sku = v.get("access_type_sku").and_then(Value::as_str).unwrap_or("");
    let token_billing = v.get("token_based_billing").and_then(Value::as_bool).unwrap_or(false);
    let reset = usable_reset(v.get("quota_reset_date_utc").and_then(Value::as_str).or_else(|| v.get("quota_reset_date").and_then(Value::as_str)));
    let mut bars = Vec::new();
    let mut detail = Vec::new();
    let mut unlimited = Vec::new();
    if let Some(snaps) = v.get("quota_snapshots").and_then(Value::as_object) {
        let mut keys: Vec<_> = snaps.keys().cloned().collect();
        keys.sort_by_key(|k| if k == "premium_interactions" { 0 } else { 1 });
        for key in keys {
            let snap = &snaps[&key];
            if snap.get("unlimited").and_then(Value::as_bool) == Some(true) {
                unlimited.push(copilot_quota_label(&key, token_billing || snap.get("token_based_billing").and_then(Value::as_bool).unwrap_or(false)));
                continue;
            }
            if snap.get("has_quota").and_then(Value::as_bool) == Some(false) && snap.get("entitlement").and_then(json_f64).unwrap_or(0.0) <= 0.0 {
                continue;
            }
            let entitlement = snap.get("entitlement").and_then(json_f64).unwrap_or(0.0);
            let remaining = snap.get("quota_remaining").and_then(json_f64).or_else(|| snap.get("remaining").and_then(json_f64)).unwrap_or(0.0);
            let percent = if entitlement > 0.0 {
                ((entitlement - remaining) / entitlement * 100.0).clamp(0.0, 100.0)
            } else {
                (100.0 - snap.get("percent_remaining").and_then(json_f64).unwrap_or(100.0)).clamp(0.0, 100.0)
            };
            let billed_tokens = token_billing || snap.get("token_based_billing").and_then(Value::as_bool).unwrap_or(false);
            let label = copilot_quota_label(&key, billed_tokens);
            if entitlement > 0.0 {
                detail.push(format!("{remaining:.1} of {entitlement:.0} {label} left"));
            }
            let limited = remaining <= 0.0 && snap.get("overage_permitted").and_then(Value::as_bool) != Some(true);
            bars.push(LimitBar {
                id: key,
                label: format!("Monthly {label}"),
                percent,
                resets_at: reset.clone(),
                severity: severity_for(percent, limited),
            });
        }
    }
    if let Some(sku_label) = copilot_sku_note(sku) {
        detail.insert(0, sku_label);
    }
    if !unlimited.is_empty() {
        detail.push(format!("{} unlimited", unlimited.join(" and ")));
    }
    PlanLimit {
        app: "copilot".into(),
        app_name: "GitHub Copilot".into(),
        plan: copilot_plan_name(plan_id, sku),
        detail: if detail.is_empty() { None } else { Some(detail.join(" · ")) },
        bars,
        fetched_at: Some(crate::util::now_ms()),
        note: if v.get("quota_snapshots").is_none() {
            Some("GitHub did not return a Copilot quota snapshot for this account.".into())
        } else {
            None
        },
    }
}

fn copilot_plan_name(plan: &str, sku: &str) -> String {
    match sku {
        "free_educational_quota" => "Copilot Education".into(),
        "free_limited_copilot" | "copilot_free" => "Copilot Free".into(),
        "copilot_pro" | "copilot_standalone_individual" => "Copilot Pro".into(),
        "copilot_pro_plus" => "Copilot Pro+".into(),
        "copilot_max" => "Copilot Max".into(),
        "copilot_standalone_seat_quota" | "copilot_business" => "Copilot Business".into(),
        "copilot_enterprise" => "Copilot Enterprise".into(),
        _ if !plan.is_empty() => format!("Copilot {}", capitalize(plan)),
        _ => "GitHub Copilot".into(),
    }
}

fn copilot_sku_note(sku: &str) -> Option<String> {
    match sku {
        "free_educational_quota" => Some("Education allowance".into()),
        "" => None,
        other => Some(other.replace('_', " ")),
    }
}

fn copilot_quota_label(id: &str, token_billing: bool) -> String {
    match id {
        "premium_interactions" if token_billing => "AI credits".into(),
        "premium_interactions" => "premium requests".into(),
        "chat" => "chat".into(),
        "completions" => "completions".into(),
        other => other.replace('_', " "),
    }
}

fn copilot_sessions() -> Vec<CopilotSession> {
    let root = home().join(".copilot/session-state");
    let Ok(entries) = fs::read_dir(root) else { return vec![] };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let id = dir.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let (cwd, updated) = copilot_workspace(&dir.join("workspace.yaml"));
        out.push(CopilotSession { id, cwd, updated, events: dir.join("events.jsonl") });
    }
    out
}

fn copilot_workspace(path: &Path) -> (String, String) {
    let Ok(txt) = fs::read_to_string(path) else { return (String::new(), String::new()) };
    let mut cwd = String::new();
    let mut updated = String::new();
    for line in txt.lines() {
        if let Some(v) = line.strip_prefix("cwd:") {
            cwd = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("updated_at:") {
            updated = v.trim().to_string();
        }
    }
    (cwd, updated)
}

fn copilot_tokens(a: &Agent, sessions: &[CopilotSession], used: &mut HashSet<String>) -> (Option<TokenUse>, Option<String>) {
    let mut best: Option<&CopilotSession> = None;
    for s in sessions {
        if used.contains(&s.id) || s.cwd.is_empty() {
            continue;
        }
        let cwd_ok = a.cwd == s.cwd || a.cwd.starts_with(&s.cwd) || s.cwd.starts_with(&a.cwd);
        if !cwd_ok {
            continue;
        }
        if best.is_none_or(|prev| s.updated > prev.updated) {
            best = Some(s);
        }
    }
    let Some(session) = best else {
        return (None, Some("Can't match this Copilot process to a saved session.".into()));
    };
    used.insert(session.id.clone());
    match cached_copilot_sum(&session.events, &session.id) {
        Some(t) if t.total > 0 || t.cost.is_some() => (Some(t), None),
        Some(_) => (None, Some("This Copilot session has no billed token totals yet.".into())),
        None => (None, Some("Couldn't read this Copilot session's usage.".into())),
    }
}

fn cached_copilot_sum(path: &Path, session_id: &str) -> Option<TokenUse> {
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
    let mut tokens = sum_copilot_events(path)?;
    tokens.session_id = Some(session_id.into());
    cache.insert(path.to_path_buf(), FileCache { mtime, len, tokens: tokens.clone() });
    Some(tokens)
}

fn sum_copilot_events(path: &Path) -> Option<TokenUse> {
    let file = fs::File::open(path).ok()?;
    let mut tokens = TokenUse { source: "copilot".into(), ..TokenUse::default() };
    let mut nano = 0.0;
    let mut saw_usage = false;
    let mut shutdown: Option<Value> = None;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        let data = v.get("data").unwrap_or(&Value::Null);
        match kind {
            "assistant.usage" => {
                add_copilot_usage(&mut tokens, data);
                if let Some(n) = data.pointer("/copilotUsage/totalNanoAiu").and_then(json_f64) {
                    nano += n;
                }
                if tokens.model.is_none() {
                    tokens.model = data.get("model").and_then(Value::as_str).map(String::from);
                }
                saw_usage = true;
            }
            "session.compaction_complete" => {
                if let Some(usage) = data.get("compactionTokensUsed") {
                    add_copilot_usage(&mut tokens, usage);
                    if let Some(n) = usage.pointer("/copilotUsage/totalNanoAiu").and_then(json_f64).or_else(|| usage.get("totalNanoAiu").and_then(json_f64)) {
                        nano += n;
                    }
                    saw_usage = true;
                }
            }
            "session.shutdown" => shutdown = Some(data.clone()),
            "session.model_change" if tokens.model.is_none() => {
                tokens.model = data.get("newModel").and_then(Value::as_str).map(String::from);
            }
            _ => {}
        }
    }
    if !saw_usage {
        if let Some(data) = shutdown {
            if let Some(metrics) = data.get("modelMetrics").and_then(Value::as_object) {
                for (model, metric) in metrics {
                    if let Some(usage) = metric.get("usage") {
                        add_copilot_usage(&mut tokens, usage);
                    }
                    if tokens.model.is_none() {
                        tokens.model = Some(model.clone());
                    }
                    if let Some(n) = metric.get("totalNanoAiu").and_then(json_f64) {
                        nano += n;
                    }
                }
            }
            if nano <= 0.0 {
                nano = data.get("totalNanoAiu").and_then(json_f64).unwrap_or(0.0);
            }
            if tokens.model.is_none() {
                tokens.model = data.get("currentModel").and_then(Value::as_str).map(String::from);
            }
        }
    }
    tokens.total = tokens.input + tokens.output + tokens.cache_read + tokens.cache_write;
    if nano > 0.0 {
        tokens.cost = Some(nano / 1_000_000_000.0 * 0.01);
    }
    Some(tokens)
}

fn add_copilot_usage(tokens: &mut TokenUse, usage: &Value) {
    let cache_read = usage.get("cacheReadTokens").and_then(Value::as_i64).or_else(|| usage.get("cachedTokens").and_then(Value::as_i64)).unwrap_or(0);
    let cache_write = usage.get("cacheWriteTokens").and_then(Value::as_i64).unwrap_or(0);
    let raw_in = usage.get("inputTokens").and_then(Value::as_i64).unwrap_or(0);
    let input = if raw_in >= cache_read + cache_write { raw_in - cache_read - cache_write } else { raw_in };
    tokens.input += input;
    tokens.output += usage.get("outputTokens").and_then(Value::as_i64).unwrap_or(0);
    tokens.cache_read += cache_read;
    tokens.cache_write += cache_write;
    tokens.reasoning += usage.get("reasoningTokens").and_then(Value::as_i64).unwrap_or(0);
}

// ------------------------------------------------------------------ Kiro

struct KiroSession {
    id: String,
    cwd: String,
    updated: String,
    tokens: Option<TokenUse>,
}

fn kiro_plan() -> PlanLimit {
    static CACHE: OnceLock<PlanCache> = OnceLock::new();
    cached_plan("kiro", "Kiro", CACHE.get_or_init(PlanCache::new), fetch_kiro_plan)
}

fn fetch_kiro_plan() -> PlanLimit {
    match kiro_acp_usage() {
        Ok(v) => plan_from_kiro(&v),
        Err(acp_err) => match run_timed("kiro-cli", &["chat", "--v2", "--no-interactive", "--trust-tools=", "/usage"], 12) {
            Ok(output) => plan_from_kiro_text(&String::from_utf8_lossy(&output)).unwrap_or_else(|| {
                missing_plan("kiro", "Kiro", format!("Kiro usage did not include a credit reading ({acp_err})."))
            }),
            Err(err) => missing_plan("kiro", "Kiro", format!("Couldn't read Kiro usage: {acp_err}; {err}")),
        },
    }
}

fn kiro_acp_usage() -> Result<Value, String> {
    let mut cmd = Command::new("kiro-cli");
    cmd.args(["acp", "--agent-engine=v3", "--auth-method=cli"])
        .current_dir(home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("Couldn't start kiro-cli acp: {e}"))?;
    let pid = child.id() as i32;
    let mut stdin = child.stdin.take().ok_or_else(|| "kiro-cli acp stdin unavailable".to_string())?;
    let stdout = child.stdout.take().ok_or_else(|| "kiro-cli acp stdout unavailable".to_string())?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let outcome = (|| {
        let deadline = Instant::now() + Duration::from_secs(12);
        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientInfo": { "name": "rex-agent-monitor", "version": "0" },
                "capabilities": {}
            }
        });
        writeln!(stdin, "{init}").map_err(|e| format!("Couldn't start Kiro usage: {e}"))?;
        stdin.flush().map_err(|e| format!("Couldn't start Kiro usage: {e}"))?;
        wait_kiro_rpc(&rx, 1, deadline)?;
        let usage = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "_kiro/account/getUsage",
            "params": {}
        });
        writeln!(stdin, "{usage}").map_err(|e| format!("Couldn't request Kiro usage: {e}"))?;
        stdin.flush().map_err(|e| format!("Couldn't request Kiro usage: {e}"))?;
        wait_kiro_rpc(&rx, 2, deadline)
    })();
    #[cfg(unix)]
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    outcome
}

fn wait_kiro_rpc(rx: &mpsc::Receiver<std::io::Result<String>>, id: i64, deadline: Instant) -> Result<Value, String> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("kiro-cli acp timed out".into());
        }
        match rx.recv_timeout(left) {
            Ok(Ok(line)) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
                if v.get("id").and_then(Value::as_i64) != Some(id) {
                    continue;
                }
                if let Some(err) = v.get("error") {
                    let msg = err.get("message").and_then(Value::as_str).unwrap_or("Kiro usage request failed");
                    return Err(msg.to_string());
                }
                return Ok(v);
            }
            Ok(Err(e)) => return Err(format!("Couldn't read Kiro usage: {e}")),
            Err(_) => return Err("kiro-cli acp timed out".into()),
        }
    }
}

fn plan_from_kiro(v: &Value) -> PlanLimit {
    let result = v.get("result").unwrap_or(v);
    if result.get("success").and_then(Value::as_bool) == Some(false) {
        let msg = result.get("message").and_then(Value::as_str).unwrap_or("Kiro usage failed");
        return missing_plan("kiro", "Kiro", msg.to_string());
    }
    let data = result.get("data").unwrap_or(result);
    let plan = data.get("planName").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("Kiro");
    let reset = kiro_reset(data.get("billingCycleReset").and_then(Value::as_str));
    let mut bars = Vec::new();
    let mut detail = Vec::new();
    if let Some(rows) = data.get("usageBreakdowns").and_then(Value::as_array) {
        for row in rows {
            let label = row
                .get("displayName")
                .and_then(Value::as_str)
                .or_else(|| row.get("resourceType").and_then(Value::as_str))
                .unwrap_or("Credits");
            let used = row.get("used").and_then(json_f64).unwrap_or(0.0);
            let limit = row.get("limit").and_then(json_f64).unwrap_or(0.0);
            let has_limit = row.get("hasLimit").and_then(Value::as_bool).unwrap_or(limit > 0.0);
            if has_limit && limit > 0.0 {
                let percent = row
                    .get("percentage")
                    .and_then(json_f64)
                    .unwrap_or_else(|| used / limit * 100.0)
                    .clamp(0.0, 100.0);
                let left = (limit - used).max(0.0);
                detail.push(format!("{} of {} {} left", fmt_credits(left), fmt_credits(limit), label.to_ascii_lowercase()));
                bars.push(LimitBar {
                    id: row.get("resourceType").and_then(Value::as_str).unwrap_or("credits").to_ascii_lowercase(),
                    label: format!("Monthly {label}"),
                    percent,
                    resets_at: reset.clone(),
                    severity: severity_for(percent, used + f64::EPSILON >= limit),
                });
            } else if used > 0.0 {
                detail.push(format!("{} {} used", fmt_credits(used), label.to_ascii_lowercase()));
            }
            let over = row.get("currentOverages").and_then(json_f64).unwrap_or(0.0);
            if over > 0.0 {
                detail.push(format!("{} overage credits", fmt_credits(over)));
            }
        }
    }
    push_kiro_credit_pool(&mut bars, &mut detail, data.get("bonusCredits"), "bonus", "Bonus");
    push_kiro_credit_pool(&mut bars, &mut detail, data.get("addOnCredits"), "addon", "Add-on");
    if data.get("overagesEnabled").and_then(Value::as_bool) == Some(true) {
        detail.push("overage on".into());
    }
    let note = if bars.is_empty() {
        Some("Kiro did not return a credit limit. Sign in with kiro-cli login.".into())
    } else {
        None
    };
    PlanLimit {
        app: "kiro".into(),
        app_name: "Kiro".into(),
        plan: plan.into(),
        detail: if detail.is_empty() { None } else { Some(detail.join(" · ")) },
        bars,
        fetched_at: Some(crate::util::now_ms()),
        note,
    }
}

fn push_kiro_credit_pool(bars: &mut Vec<LimitBar>, detail: &mut Vec<String>, pool: Option<&Value>, id_prefix: &str, kind: &str) {
    let Some(rows) = pool.and_then(Value::as_array) else { return };
    for (i, row) in rows.iter().enumerate() {
        let name = row
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| row.get("displayName").and_then(Value::as_str))
            .unwrap_or(kind);
        let used = row.get("used").and_then(json_f64).unwrap_or(0.0);
        let total = row.get("total").and_then(json_f64).or_else(|| row.get("limit").and_then(json_f64)).unwrap_or(0.0);
        if total <= 0.0 {
            continue;
        }
        let percent = row.get("percentage").and_then(json_f64).unwrap_or_else(|| used / total * 100.0).clamp(0.0, 100.0);
        let left = (total - used).max(0.0);
        let mut label = name.to_string();
        if let Some(days) = row.get("daysUntilExpiry").and_then(json_f64) {
            label = format!("{name} · {} days left", days.round() as i64);
        }
        detail.push(format!("{} of {} {} left", fmt_credits(left), fmt_credits(total), name.to_ascii_lowercase()));
        bars.push(LimitBar {
            id: format!("{id_prefix}-{i}"),
            label,
            percent,
            resets_at: None,
            severity: severity_for(percent, used + f64::EPSILON >= total),
        });
    }
}

fn plan_from_kiro_text(text: &str) -> Option<PlanLimit> {
    let mut plan = "Kiro".to_string();
    let mut reset = None;
    let mut bars = Vec::new();
    let mut detail = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.contains("Estimated Usage") {
            let parts: Vec<&str> = line.split('|').map(str::trim).collect();
            if let Some(name) = parts.last().copied().filter(|s| !s.is_empty() && !s.contains("resets")) {
                plan = name.to_string();
            }
            if let Some(at) = line.split("resets on ").nth(1) {
                let date = at.split('|').next().unwrap_or("").trim();
                reset = kiro_reset(Some(date));
            }
        }
        if let Some(rest) = line.strip_prefix("Credits (") {
            if let Some((used, after)) = parse_leading_f64(rest) {
                if let Some(limit_txt) = after.strip_prefix(" of ") {
                    if let Some((limit, _)) = parse_leading_f64(limit_txt) {
                        if limit > 0.0 {
                            let percent = line
                                .rsplit_once(',')
                                .and_then(|(_, pct)| pct.trim().trim_end_matches('%').parse::<f64>().ok())
                                .unwrap_or(used / limit * 100.0)
                                .clamp(0.0, 100.0);
                            detail.push(format!("{} of {} credits left", fmt_credits((limit - used).max(0.0)), fmt_credits(limit)));
                            bars.push(LimitBar {
                                id: "credit".into(),
                                label: "Monthly Credits".into(),
                                percent,
                                resets_at: reset.clone(),
                                severity: severity_for(percent, used + f64::EPSILON >= limit),
                            });
                        }
                    }
                } else if after.starts_with(" used") {
                    detail.push(format!("{} credits used", fmt_credits(used)));
                }
            }
        }
        if line.eq_ignore_ascii_case("Overages: Enabled") {
            detail.push("overage on".into());
        }
    }
    if bars.is_empty() && detail.is_empty() {
        return None;
    }
    Some(PlanLimit {
        app: "kiro".into(),
        app_name: "Kiro".into(),
        plan,
        detail: if detail.is_empty() { None } else { Some(detail.join(" · ")) },
        bars,
        fetched_at: Some(crate::util::now_ms()),
        note: None,
    })
}

fn parse_leading_f64(s: &str) -> Option<(f64, &str)> {
    let s = s.trim_start();
    let end = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    let n = s[..end].parse().ok()?;
    Some((n, &s[end..]))
}

fn kiro_reset(raw: Option<&str>) -> Option<String> {
    let s = usable_reset(raw)?;
    if s.len() == 10 && s.as_bytes().get(4) == Some(&b'-') && s.as_bytes().get(7) == Some(&b'-') {
        Some(format!("{s}T00:00:00Z"))
    } else {
        Some(s)
    }
}

fn fmt_credits(n: f64) -> String {
    if (n - n.round()).abs() < 0.05 {
        format!("{:.0}", n)
    } else {
        format!("{:.1}", n)
    }
}

fn kiro_sessions() -> Vec<KiroSession> {
    let root = home().join(".kiro/sessions");
    let mut out = Vec::new();
    let cli = root.join("cli");
    if let Ok(entries) = fs::read_dir(&cli) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(session) = read_kiro_cli_session(&path) {
                out.push(session);
            }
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
                let path = session.path();
                if !path.is_dir() {
                    continue;
                }
                if let Some(found) = read_kiro_v3_session(&path) {
                    out.push(found);
                }
            }
        }
    }
    out
}

fn read_kiro_cli_session(path: &Path) -> Option<KiroSession> {
    let txt = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&txt).ok()?;
    let id = v.get("session_id").and_then(Value::as_str).unwrap_or("").to_string();
    if id.is_empty() {
        return None;
    }
    let mut tokens = kiro_tokens_from_value(&v);
    if tokens.is_none() {
        let log = path.with_extension("jsonl");
        tokens = kiro_tokens_from_log(&log);
    }
    if let Some(tokens) = tokens.as_mut() {
        tokens.session_id = Some(id.clone());
        if tokens.model.is_none() {
            tokens.model = v.pointer("/session_state/rts_model_state/model_info/model_id").and_then(Value::as_str).map(String::from);
        }
    }
    Some(KiroSession {
        id,
        cwd: v.get("cwd").and_then(Value::as_str).unwrap_or("").to_string(),
        updated: v.get("updated_at").and_then(Value::as_str).unwrap_or("").to_string(),
        tokens,
    })
}

fn read_kiro_v3_session(dir: &Path) -> Option<KiroSession> {
    let txt = fs::read_to_string(dir.join("session.json")).ok()?;
    let v: Value = serde_json::from_str(&txt).ok()?;
    let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    if id.is_empty() {
        return None;
    }
    let cwd = v
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .or_else(|| v.get("rootPaths").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let mut tokens = kiro_tokens_from_value(&v);
    if tokens.is_none() {
        for name in ["session_metadata.json", "messages.jsonl", "conversation_log.jsonl"] {
            let path = dir.join(name);
            tokens = if name.ends_with(".json") {
                fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).and_then(|meta| kiro_tokens_from_value(&meta))
            } else {
                kiro_tokens_from_log(&path)
            };
            if tokens.is_some() {
                break;
            }
        }
    }
    if let Some(tokens) = tokens.as_mut() {
        tokens.session_id = Some(id.clone());
    }
    Some(KiroSession {
        id,
        cwd,
        updated: v.get("lastModifiedAt").and_then(Value::as_str).unwrap_or("").to_string(),
        tokens,
    })
}

fn kiro_tokens(a: &Agent, sessions: &[KiroSession], used: &mut HashSet<String>) -> (Option<TokenUse>, Option<String>) {
    let mut best: Option<&KiroSession> = None;
    for s in sessions {
        if used.contains(&s.id) || s.cwd.is_empty() {
            continue;
        }
        let cwd_ok = a.cwd == s.cwd || a.cwd.starts_with(&s.cwd) || s.cwd.starts_with(&a.cwd);
        if !cwd_ok {
            continue;
        }
        if best.is_none_or(|prev| s.updated > prev.updated || (s.updated == prev.updated && a.cwd == s.cwd && a.cwd != prev.cwd)) {
            best = Some(s);
        }
    }
    let Some(session) = best else {
        return (None, Some("Can't match this Kiro process to a saved session.".into()));
    };
    used.insert(session.id.clone());
    match &session.tokens {
        Some(t) => (Some(t.clone()), None),
        None => (None, Some("This Kiro session has no token totals yet.".into())),
    }
}

fn kiro_tokens_from_log(path: &Path) -> Option<TokenUse> {
    let file = fs::File::open(path).ok()?;
    let mut tokens = TokenUse { source: "kiro".into(), ..TokenUse::default() };
    let mut any = false;
    let mut seen = HashSet::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let key = v
            .get("message_id")
            .or_else(|| v.get("messageId"))
            .and_then(Value::as_str)
            .map(String::from);
        if let Some(key) = &key {
            if !seen.insert(key.clone()) {
                continue;
            }
        }
        if add_kiro_from_value(&mut tokens, &v) {
            any = true;
        }
    }
    finish_kiro_tokens(tokens, any)
}

fn kiro_tokens_from_value(v: &Value) -> Option<TokenUse> {
    let mut tokens = TokenUse { source: "kiro".into(), ..TokenUse::default() };
    let any = add_kiro_from_value(&mut tokens, v);
    finish_kiro_tokens(tokens, any)
}

fn finish_kiro_tokens(mut tokens: TokenUse, any: bool) -> Option<TokenUse> {
    if !any {
        return None;
    }
    tokens.total = tokens.input + tokens.output + tokens.cache_read + tokens.cache_write + tokens.reasoning;
    Some(tokens)
}

fn add_kiro_from_value(tokens: &mut TokenUse, v: &Value) -> bool {
    let mut any = false;
    for key in ["user_turn_metadatas", "userTurnMetadatas", "promptTurnSummaries"] {
        if let Some(rows) = v.pointer(&format!("/session_state/conversation_metadata/{key}")).or_else(|| v.get(key)).and_then(Value::as_array) {
            for row in rows {
                if add_kiro_counts(tokens, row) {
                    any = true;
                } else if let Some(usage) = row.get("tokenUsage").or_else(|| row.get("usage")) {
                    any |= add_kiro_counts(tokens, usage);
                }
            }
            if any {
                return true;
            }
        }
    }
    if let Some(usage) = v.get("tokenUsage").or_else(|| v.get("usage")).or_else(|| v.pointer("/session_state/conversation_metadata/last_context_usage")) {
        any |= add_kiro_counts(tokens, usage);
    }
    any |= add_kiro_counts(tokens, v);
    any
}

fn add_kiro_counts(tokens: &mut TokenUse, usage: &Value) -> bool {
    let cache_read = kiro_i64(usage, &["cache_read_input_token_count", "cache_read_input_tokens", "cacheReadInputTokens", "cacheReadTokens", "cachedTokens"]).unwrap_or(0);
    let cache_write = kiro_i64(usage, &["cache_write_input_token_count", "cache_write_input_tokens", "cacheWriteInputTokens", "cacheWriteTokens", "cachedWriteTokens"]).unwrap_or(0);
    let uncached = kiro_i64(usage, &["uncached_input_tokens", "uncachedInputTokens"]);
    let raw_in = kiro_i64(usage, &["input_token_count", "input_tokens", "inputTokens"]);
    let output = kiro_i64(usage, &["output_token_count", "output_tokens", "outputTokens"]).unwrap_or(0);
    let reasoning = kiro_i64(usage, &["thoughtTokens", "reasoningTokens", "reasoning_tokens"]).unwrap_or(0);
    if uncached.is_none() && raw_in.is_none() && cache_read == 0 && cache_write == 0 && output == 0 && reasoning == 0 {
        return false;
    }
    let input = if let Some(n) = uncached {
        n
    } else if let Some(raw) = raw_in {
        if raw >= cache_read + cache_write { raw - cache_read - cache_write } else { raw }
    } else {
        0
    };
    tokens.input += input;
    tokens.output += output;
    tokens.cache_read += cache_read;
    tokens.cache_write += cache_write;
    tokens.reasoning += reasoning;
    if tokens.model.is_none() {
        tokens.model = usage
            .get("model")
            .or_else(|| usage.get("modelId"))
            .or_else(|| usage.get("model_id"))
            .and_then(Value::as_str)
            .map(String::from);
    }
    true
}

fn kiro_i64(v: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|k| v.get(*k).and_then(|n| n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)).or_else(|| n.as_f64().map(|f| f.round() as i64))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_uses_latest_cumulative_totals_and_unexpired_limits() {
        let log = r#"
{"type":"session_meta","payload":{"id":"codex-session","source":"cli"}}
{"type":"turn_context","payload":{"model":"codex-model"}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20,"output_tokens":5,"total_tokens":25}}}}
{"type":"event_msg","timestamp":"2026-01-02T00:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":60,"cache_write_input_tokens":10,"output_tokens":25,"reasoning_output_tokens":5,"total_tokens":125}}}}
{"type":"event_msg","timestamp":"2026-01-02T01:00:00Z","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","plan_type":"pro","primary":{"window_minutes":300,"used_percent":42,"resets_at":1767315600},"secondary":{"window_minutes":10080,"used_percent":12,"resets_at":1767830400}}}}
{"type":"event_msg","timestamp":"2026-01-02T01:00:01Z","payload":{"type":"token_count","rate_limits":{"limit_id":"other","plan_type":"pro"}}}
{"type":"event_msg","payload":
"#;
        let rollout = read_codex_rollout(log.as_bytes()).unwrap();
        let tokens = rollout.tokens.unwrap();
        assert_eq!((tokens.input, tokens.cache_read, tokens.cache_write, tokens.output, tokens.reasoning, tokens.total), (30, 60, 10, 25, 5, 125));
        assert_eq!(tokens.session_id.as_deref(), Some("codex-session"));
        assert_eq!(tokens.model.as_deref(), Some("codex-model"));
        let at = util::parse_iso_ms("2026-01-02T01:00:00Z").unwrap();
        let plan = codex_plan(rollout.limit.clone(), at - 1.0);
        assert_eq!(plan.plan, "Pro");
        assert_eq!(plan.fetched_at, Some(at));
        assert_eq!(plan.bars.len(), 2);
        assert_eq!(plan.bars[0].percent, 42.0);
        let plan = codex_plan(rollout.limit, at);
        assert_eq!(plan.bars.len(), 1);
        assert_eq!(plan.bars[0].label, "Weekly");
    }

    #[test]
    fn codex_excludes_subagent_rollouts() {
        let log = r#"{"type":"session_meta","payload":{"id":"child","source":{"subagent":{"thread_spawn":{}}}}}"#;
        assert!(read_codex_rollout(log.as_bytes()).is_none());
    }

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

    #[test]
    fn reads_antigravity_remaining_quota() {
        let v: Value = serde_json::from_str(
            r#"{
              "status": "SUCCESS",
              "command": {
                "data": {
                  "description": "Quota is shared within each group.",
                  "groups": [{
                    "name": "Gemini Models",
                    "buckets": [
                      { "id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.81, "reset_time": "2027-01-02T21:38:47Z" },
                      { "id": "gemini-5h", "window": "5h", "remaining_fraction": 1, "reset_time": "1970-01-01T00:00:00Z" },
                      { "id": "3p-5h", "window": "5h", "disabled": true, "remaining_fraction": 1 }
                    ]
                  }]
                }
              }
            }"#,
        )
        .unwrap();
        let plan = plan_from_agy(&v);
        assert_eq!(plan.bars.len(), 2);
        assert_eq!(plan.bars[0].label, "Gemini Models weekly");
        assert!((plan.bars[0].percent - 19.0).abs() < 0.01);
        assert_eq!(plan.bars[0].resets_at.as_deref(), Some("2027-01-02T21:38:47Z"));
        assert_eq!(plan.bars[1].percent, 0.0);
        assert!(plan.bars[1].resets_at.is_none());
        assert!(plan.detail.as_deref().unwrap().contains("81% left"));
    }

    #[test]
    fn reads_copilot_ai_credits_left() {
        let v: Value = serde_json::from_str(
            r#"{
              "copilot_plan": "individual",
              "access_type_sku": "free_educational_quota",
              "token_based_billing": true,
              "quota_reset_date_utc": "2027-01-01T00:00:00.000Z",
              "quota_snapshots": {
                "chat": { "unlimited": true, "has_quota": true, "entitlement": 0, "percent_remaining": 100 },
                "completions": { "unlimited": true, "has_quota": true, "entitlement": 0, "percent_remaining": 100 },
                "premium_interactions": {
                  "unlimited": false,
                  "has_quota": true,
                  "entitlement": 200,
                  "remaining": 198,
                  "quota_remaining": 198.1,
                  "percent_remaining": 99,
                  "token_based_billing": true,
                  "overage_permitted": false
                }
              }
            }"#,
        )
        .unwrap();
        let plan = plan_from_copilot(&v);
        assert_eq!(plan.plan, "Copilot Education");
        assert_eq!(plan.bars.len(), 1);
        assert_eq!(plan.bars[0].label, "Monthly AI credits");
        assert!((plan.bars[0].percent - 0.95).abs() < 0.01);
        assert_eq!(plan.bars[0].resets_at.as_deref(), Some("2027-01-01T00:00:00.000Z"));
        assert!(plan.detail.as_deref().unwrap().contains("198.1 of 200 AI credits left"));
        assert!(plan.detail.as_deref().unwrap().contains("chat and completions unlimited"));
    }

    #[test]
    fn splits_copilot_cached_input_from_billed_input() {
        let mut tokens = TokenUse::default();
        add_copilot_usage(
            &mut tokens,
            &serde_json::json!({
                "inputTokens": 100,
                "outputTokens": 20,
                "cacheReadTokens": 70,
                "cacheWriteTokens": 10,
                "reasoningTokens": 4
            }),
        );
        assert_eq!(tokens.input, 20);
        assert_eq!(tokens.output, 20);
        assert_eq!(tokens.cache_read, 70);
        assert_eq!(tokens.cache_write, 10);
        assert_eq!(tokens.reasoning, 4);
    }

    #[test]
    fn reads_antigravity_conversation_path() {
        let blob = b"....%file:///home/user/code/myproject.%file:///home/user/code/myproject";
        assert_eq!(file_uri_path(blob).as_deref(), Some("/home/user/code/myproject"));
    }

    fn pb_key(field: u32, wire: u8) -> Vec<u8> {
        encode_varint(((field as u64) << 3) | u64::from(wire))
    }

    fn encode_varint(mut n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut b = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                b |= 0x80;
            }
            out.push(b);
            if n == 0 {
                break;
            }
        }
        out
    }

    fn pb_bytes_field(field: u32, bytes: &[u8]) -> Vec<u8> {
        let mut out = pb_key(field, 2);
        out.extend(encode_varint(bytes.len() as u64));
        out.extend(bytes);
        out
    }

    fn pb_varint_field(field: u32, n: u64) -> Vec<u8> {
        let mut out = pb_key(field, 0);
        out.extend(encode_varint(n));
        out
    }

    #[test]
    fn sums_antigravity_generation_usage() {
        let mut usage = pb_varint_field(2, 1200);
        usage.extend(pb_varint_field(3, 80));
        let mut nested = pb_bytes_field(4, &usage);
        nested.extend(pb_bytes_field(19, b"gemini-helium-high"));
        let blob = pb_bytes_field(1, &nested);
        let (input, output, model) = agy_gen_usage(&blob).unwrap();
        assert_eq!(input, 1200);
        assert_eq!(output, 80);
        assert_eq!(model.as_deref(), Some("gemini-helium-high"));
    }

    #[test]
    fn reads_kiro_credit_limit() {
        let v: Value = serde_json::from_str(
            r#"{
              "result": {
                "success": true,
                "data": {
                  "planName": "KIRO FREE",
                  "billingCycleReset": "2027-01-01",
                  "overagesEnabled": false,
                  "usageBreakdowns": [{
                    "resourceType": "CREDIT",
                    "displayName": "Credits",
                    "used": 0,
                    "limit": 50,
                    "percentage": 0,
                    "currentOverages": 0,
                    "hasLimit": true
                  }],
                  "bonusCredits": [{ "name": "Trial credits", "used": 10, "total": 500, "daysUntilExpiry": 364 }],
                  "addOnCredits": []
                }
              }
            }"#,
        )
        .unwrap();
        let plan = plan_from_kiro(&v);
        assert_eq!(plan.plan, "KIRO FREE");
        assert_eq!(plan.bars.len(), 2);
        assert_eq!(plan.bars[0].label, "Monthly Credits");
        assert_eq!(plan.bars[0].percent, 0.0);
        assert_eq!(plan.bars[0].resets_at.as_deref(), Some("2027-01-01T00:00:00Z"));
        assert_eq!(plan.bars[1].label, "Trial credits · 364 days left");
        assert!((plan.bars[1].percent - 2.0).abs() < 0.01);
        assert!(plan.detail.as_deref().unwrap().contains("50 of 50 credits left"));
        assert!(plan.detail.as_deref().unwrap().contains("490 of 500 trial credits left"));
    }

    #[test]
    fn reads_kiro_usage_text() {
        let plan = plan_from_kiro_text(
            "Estimated Usage | resets on 2027-01-01 | KIRO FREE\nCredits (12.5 of 50 covered in plan), 25.0%\n",
        )
        .unwrap();
        assert_eq!(plan.plan, "KIRO FREE");
        assert_eq!(plan.bars.len(), 1);
        assert!((plan.bars[0].percent - 25.0).abs() < 0.01);
        assert_eq!(plan.bars[0].resets_at.as_deref(), Some("2027-01-01T00:00:00Z"));
        assert!(plan.detail.as_deref().unwrap().contains("37.5 of 50 credits left"));
    }

    #[test]
    fn sums_kiro_turn_token_counts() {
        let v = serde_json::json!({
            "session_state": {
                "conversation_metadata": {
                    "user_turn_metadatas": [
                        {
                            "input_token_count": 100,
                            "output_token_count": 20,
                            "cache_read_input_token_count": 40,
                            "cache_write_input_token_count": 10
                        },
                        {
                            "uncachedInputTokens": 5,
                            "outputTokens": 2,
                            "cacheReadInputTokens": 3
                        }
                    ]
                }
            }
        });
        let tokens = kiro_tokens_from_value(&v).unwrap();
        assert_eq!(tokens.input, 55);
        assert_eq!(tokens.output, 22);
        assert_eq!(tokens.cache_read, 43);
        assert_eq!(tokens.cache_write, 10);
        assert_eq!(tokens.total, 130);
    }
}
