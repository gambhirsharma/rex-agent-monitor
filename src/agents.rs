// Agent detection, process-tree aggregation and "why is this so big?" analysis.
use crate::procs::{my_uid, read_cwd, started_at_ms, MemCache, MemDetail, Proc, ProcTable, SystemMem};
use crate::rex::RexBlock;
use crate::util::{basename, now_ms, parse_iso_ms, take_chars};
use regex::Regex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

// ---------------------------------------------------------------- signatures

pub struct Sig {
    pub id: &'static str,
    pub name: &'static str,
    pub kind: &'static str, // "agent" | "runtime" | "service"
    names: &'static [&'static str], // exact basenames (exe / argv0 / script)
    cmd: Option<Regex>,             // substring match on the full command line
    exe: Option<Regex>,
}

fn sig(id: &'static str, name: &'static str, kind: &'static str, names: &'static [&'static str], exe: Option<&str>, cmd: Option<&str>) -> Sig {
    Sig { id, name, kind, names, exe: exe.map(|r| Regex::new(r).unwrap()), cmd: cmd.map(|r| Regex::new(r).unwrap()) }
}

/// T3 Code launches and manages agents itself; they're listed separately and labelled with it.
const T3: &str = "t3-code";

static SIGS: LazyLock<Vec<Sig>> = LazyLock::new(|| {
    vec![
        sig("claude-code", "Claude Code", "agent", &["claude"], Some(r"/claude/versions/"), Some(r"@anthropic-ai/claude-code")),
        sig("opencode", "opencode", "agent", &["opencode"], None, None),
        sig("codex", "Codex", "agent", &["codex"], None, None),
        sig("gemini", "Gemini CLI", "agent", &["gemini"], None, Some(r"@google/gemini-cli")),
        sig("aider", "Aider", "agent", &["aider"], None, None),
        sig("cursor-agent", "Cursor Agent", "agent", &["cursor-agent"], None, None),
        sig("goose", "Goose", "agent", &["goose"], None, None),
        sig("amp", "Amp", "agent", &["amp"], None, Some(r"@sourcegraph/amp")),
        sig("crush", "Crush", "agent", &["crush"], None, None),
        sig("qwen", "Qwen Code", "agent", &["qwen"], None, Some(r"@qwen-code/")),
        sig("copilot", "Copilot CLI", "agent", &["copilot"], None, Some(r"@github/copilot")),
        sig("antigravity", "Antigravity", "agent", &["agy", "antigravity"], None, Some(r"antigravity")),
        sig("kiro", "Kiro CLI", "agent", &["kiro-cli", "q"], None, None),
        sig("pi", "pi", "agent", &[], None, Some(r"@mariozechner/pi-coding-agent")),
        sig("ollama", "Ollama", "runtime", &["ollama"], None, None),
        sig("llama-server", "llama.cpp server", "runtime", &["llama-server"], None, None),
        sig("lmstudio", "LM Studio", "runtime", &["lms", "lm-studio"], None, None),
        // Last, so an agent T3 Code launches is matched as itself first.
        sig(T3, "T3 Code", "service", &["t3"], Some(r"/\.t3/runtime/|/t3code-bin/"), None),
    ]
});

fn find_sig(id: &str) -> Option<&'static Sig> {
    SIGS.iter().find(|s| s.id == id)
}

fn app_name(id: &str) -> String {
    find_sig(id).map(|s| s.name.to_string()).unwrap_or_else(|| id.to_string())
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}

re!(INTERPRETERS, r"^(node|bun|deno|python[\d.]*|uv|ruby)$");
re!(BROWSER_COMM, r"^(chrome|chromium|chrome_crashpad|headless_shell|firefox|msedge)");
re!(BROWSER_EXE, r"(chrome-linux|chromium|ms-playwright|puppeteer)");
re!(LSP, r"(language-server|langserver|gopls|pyright|rust-analyzer|clangd|tsserver|typescript-language|jdtls|lua-language|vscode-.*-server|biome|eslint_d)");
re!(RUNNER, r"\b(?:npm exec|npx|pnpm dlx|pnpx|bunx|bun x|uvx|uv tool run|uv run|pipx run|yarn dlx)\s+(?:(?:-y|--yes|-q|--quiet|--from\s+\S+|--package[= ]\S+|--)\s+)*(\S+)");
re!(DOCKER, r"\bdocker run\b.*?\s([\w./-]+(?::[\w.-]+)?)\s*(?:$|-)");
re!(PKG_VERSION, r"@(latest|next|[\d^~][\w.-]*)$");
re!(MCP, r"(?i)mcp");
re!(SCRIPT_EXT, r"\.(js|mjs|cjs|py|ts)$");
re!(SHELLS, r"^(bash|zsh|sh|fish|dash)$");
re!(DASH_C, r"^-c\s+");
re!(EVAL_SQ, r"\beval '((?:[^']|'\\'')*)'");
re!(EVAL_DQ, r#"\beval "((?:[^"\\]|\\.)*)""#);
re!(WS, r"\s+");

fn is_interpreter(path: &str) -> bool {
    INTERPRETERS.is_match(basename(path))
}

fn kiro_usage_probe(p: &Proc) -> bool {
    let named = |s: &str| {
        let b = basename(s);
        let b = b.strip_suffix(" (deleted)").unwrap_or(b);
        b == "kiro-cli" || b == "q"
    };
    let is_kiro = named(&p.exe) || p.argv.first().is_some_and(|a| named(a)) || p.comm == "kiro-cli" || p.comm == "q";
    is_kiro && p.argv.iter().any(|a| a == "acp" || a == "/usage")
}

fn match_sig(p: &Proc) -> Option<&'static Sig> {
    if p.uid != my_uid() {
        return None;
    }
    // `claude --chrome-native-host` is the browser extension's helper, not a session.
    if p.argv.iter().any(|a| a == "--chrome-native-host") {
        return None;
    }
    // Usage probes started by the monitor are not coding sessions.
    if kiro_usage_probe(p) {
        return None;
    }
    let mut names: HashSet<String> = HashSet::new();
    if !p.exe.is_empty() {
        let b = basename(&p.exe);
        names.insert(b.strip_suffix(" (deleted)").unwrap_or(b).to_string());
    }
    if let Some(a0) = p.argv.first() {
        names.insert(basename(a0).to_string());
        // node /path/to/gemini  |  python -m aider  |  bun x.js
        if is_interpreter(if p.exe.is_empty() { a0 } else { &p.exe }) {
            if let Some(script) = p.argv[1..].iter().find(|a| !a.starts_with('-')) {
                names.insert(basename(script).to_string());
                if script.ends_with("/@openai/codex/bin/codex.js") || script == "@openai/codex/bin/codex.js" {
                    names.insert("codex".into());
                }
            }
            if let Some(m) = p.argv.iter().position(|a| a == "-m") {
                if let Some(next) = p.argv.get(m + 1).filter(|s| !s.is_empty()) {
                    names.insert(next.clone());
                }
            }
        }
    }
    let cmd = p.cmdline();
    SIGS.iter().find(|s| {
        s.names.iter().any(|n| names.contains(*n))
            || s.exe.as_ref().is_some_and(|r| r.is_match(&p.exe))
            || s.cmd.as_ref().is_some_and(|r| r.is_match(&cmd))
    })
}

// ---------------------------------------------------------------- types

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProcRow {
    pub pid: i32,
    pub ppid: i32,
    pub depth: usize,
    pub name: String,
    pub cmd: String,
    pub cpu_pct: f64,
    pub rss_kb: i64,
    pub pss_kb: i64,
    pub anon_kb: i64,
    pub swap_kb: i64,
    pub threads: i64,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Component {
    pub pid: i32, // root pid of this subtree (a direct child of the agent)
    pub start_ticks: u64,
    pub label: String,
    pub category: &'static str, // mcp | browser | lsp | shell | subagent | process
    pub proc_count: usize,
    pub pss_kb: i64,
    pub rss_kb: i64,
    pub cpu_pct: f64,
    pub has_browser: bool,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SelfStats {
    pub pss_kb: i64,
    pub anon_kb: i64,
    pub rss_kb: i64,
    pub cpu_pct: f64,
    pub swap_kb: i64,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AgentRex {
    #[serde(flatten)]
    pub block: RexBlock,
    pub in_rex: bool,
}

#[derive(Serialize, Clone, Copy, Debug)]
pub struct HistPoint {
    pub t: f64,
    pub mem: i64,
    pub cpu: f64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Hint {
    pub level: &'static str, // info | warning | serious | critical
    pub text: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    pub key: String, // pid:startTicks, stable across samples
    pub pid: i32,
    pub start_ticks: u64,
    pub app: String,
    pub app_name: String,
    pub kind: &'static str,
    pub cmd: String,
    pub cwd: String,
    pub started_at: f64,
    // totals (whole tree)
    pub pss_kb: i64,
    pub rss_kb: i64,
    pub swap_kb: i64,
    pub cpu_pct: f64,
    pub proc_count: usize,
    pub threads: i64,
    // the agent process itself
    #[serde(rename = "self")]
    pub self_: SelfStats,
    pub components: Vec<Component>,
    pub rex: Option<AgentRex>,
    pub host: Option<String>, // app that launched and manages this agent, e.g. "T3 Code"
    pub parent_desc: String,  // for non-Rex agents: what launched it
    pub hints: Vec<Hint>,
    pub history: Vec<HistPoint>,
    pub growth_kb_per_min: Option<f64>,
    pub tree_pids: Vec<i32>, // includes root
}

// ---------------------------------------------------------------- build

const HISTORY_MAX: usize = 300; // ~10 min at 2s

/// State carried between samples: memory cache and per-agent history.
#[derive(Default)]
pub struct Builder {
    pub mem: MemCache,
    histories: HashMap<String, Vec<HistPoint>>,
}

struct Cand {
    sig: Option<&'static Sig>,
    app: String,
}

impl Cand {
    fn is_service(&self) -> bool {
        self.sig.is_some_and(|s| s.kind == "service")
    }
}

fn is_t3_cgroup(cgroup: &str) -> bool {
    cgroup.lines().any(|l| l.split('/').any(|part| part == "t3code.service"))
}

fn children_map(procs: &ProcTable) -> HashMap<i32, Vec<i32>> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for p in procs.values() {
        if p.state == "Z" {
            continue; // zombies: already exited, hold no memory, just not reaped yet
        }
        children.entry(p.ppid).or_default().push(p.pid);
    }
    children
}

fn subtree(children: &HashMap<i32, Vec<i32>>, start: i32) -> Vec<i32> {
    let mut out = vec![];
    let mut stack = vec![start];
    while let Some(x) = stack.pop() {
        out.push(x);
        if let Some(k) = children.get(&x) {
            stack.extend(k.iter().copied());
        }
    }
    out
}

impl Builder {
    pub fn build_agents(&mut self, procs: &ProcTable, blocks: &[RexBlock]) -> Vec<Agent> {
        let children = children_map(procs);

        // Candidates: signature matches + anything Rex says is an agent (program_status owner).
        let mut cand: HashMap<i32, Cand> = HashMap::new();
        let mut order: Vec<i32> = vec![];
        for p in procs.values() {
            if let Some(s) = match_sig(p) {
                cand.insert(p.pid, Cand { sig: Some(s), app: s.id.to_string() });
                order.push(p.pid);
            }
        }
        for b in blocks {
            if let (Some(ap), Some(app)) = (b.app_pid, b.app.as_ref()) {
                if ap != 0 && !app.is_empty() && procs.contains_key(&ap) && !cand.contains_key(&ap) {
                    cand.insert(ap, Cand { sig: find_sig(app), app: app.clone() });
                    order.push(ap);
                }
            }
        }

        // Agents under a service (T3 Code) get their own row, so the service's tree leaves them out.
        let mut service_children = children.clone();
        for kids in service_children.values_mut() {
            kids.retain(|k| cand.get(k).is_none_or(|c| c.is_service()));
        }

        // Keep only outermost candidates; nested ones (e.g. `opencode serve` under `opencode`) roll up.
        let is_nested = |pid: i32| {
            let service = cand[&pid].is_service();
            let mut cur = procs.get(&pid).map(|p| p.ppid);
            for _ in 0..64 {
                match cur {
                    Some(c) if c > 1 => {
                        if cand.get(&c).is_some_and(|x| service || !x.is_service()) {
                            return true;
                        }
                        cur = procs.get(&c).map(|p| p.ppid);
                    }
                    _ => break,
                }
            }
            false
        };

        // Rex: map shell pid -> block. Agent belongs to the block whose shell is an ancestor.
        let mut by_shell: HashMap<i32, &RexBlock> = HashMap::new();
        for b in blocks {
            if let Some(s) = b.shell_pid.filter(|&s| s != 0) {
                by_shell.insert(s, b);
            }
        }
        let find_block = |pid: i32| -> Option<&RexBlock> {
            let mut cur = Some(pid);
            for _ in 0..64 {
                match cur {
                    Some(c) if c > 1 => {
                        if let Some(b) = by_shell.get(&c) {
                            return Some(*b);
                        }
                        cur = procs.get(&c).map(|p| p.ppid);
                    }
                    _ => break,
                }
            }
            None
        };

        // T3 Code if it's an ancestor (nearer than any Rex shell). Agents that were detached
        // from T3's process tree are still in its systemd unit.
        let find_host = |pid: i32| -> Option<String> {
            let mut cur = procs.get(&pid).map(|p| p.ppid);
            for _ in 0..64 {
                match cur {
                    Some(c) if c > 1 => {
                        if by_shell.contains_key(&c) {
                            return None;
                        }
                        if cand.get(&c).is_some_and(|x| x.app == T3) {
                            return Some(app_name(T3));
                        }
                        cur = procs.get(&c).map(|p| p.ppid);
                    }
                    _ => break,
                }
            }
            let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
            is_t3_cgroup(&cgroup).then(|| app_name(T3))
        };

        let mut agents = vec![];
        let now = now_ms();
        let mut seen: HashSet<String> = HashSet::new();

        for &pid in &order {
            let c = &cand[&pid];
            if is_nested(pid) {
                continue;
            }
            let root = &procs[&pid];
            let key = format!("{pid}:{}", root.start_ticks);
            seen.insert(key.clone());

            // Walk the tree, collecting per-process detail.
            let children = if c.is_service() { &service_children } else { &children };
            let tree_pids = subtree(children, pid);
            let mut mem: HashMap<i32, MemDetail> = HashMap::with_capacity(tree_pids.len());
            for &t in &tree_pids {
                mem.insert(t, self.mem.get(&procs[&t], t == pid));
            }
            let sum_i = |pids: &[i32], f: &dyn Fn(&Proc, &MemDetail) -> i64| -> i64 { pids.iter().map(|x| f(&procs[x], &mem[x])).sum() };
            let sum_f = |pids: &[i32], f: &dyn Fn(&Proc) -> f64| -> f64 { pids.iter().map(|x| f(&procs[x])).sum() };

            // Component roots: direct children, except nested processes of the same app
            // (e.g. `opencode serve`) are flattened so their MCP servers show up individually.
            let mut components: Vec<Component> = vec![];
            #[allow(clippy::too_many_arguments)]
            fn add_components(
                parent: i32,
                depth: usize,
                c: &Cand,
                procs: &ProcTable,
                children: &HashMap<i32, Vec<i32>>,
                cand: &HashMap<i32, Cand>,
                mem: &HashMap<i32, MemDetail>,
                out: &mut Vec<Component>,
            ) {
                for &cp in children.get(&parent).map(|v| v.as_slice()).unwrap_or(&[]) {
                    let cp_proc = &procs[&cp];
                    if depth < 4 && cand.get(&cp).is_some_and(|x| x.app == c.app) {
                        let args = take_chars(&cp_proc.argv.get(1..).unwrap_or(&[]).join(" "), 50);
                        out.push(Component {
                            pid: cp,
                            start_ticks: cp_proc.start_ticks,
                            label: format!("{} helper: {}", app_name(&c.app), if args.is_empty() { cp_proc.comm.clone() } else { args }),
                            category: "process",
                            proc_count: 1,
                            pss_kb: mem[&cp].pss_kb,
                            rss_kb: cp_proc.rss_kb,
                            cpu_pct: cp_proc.cpu_pct,
                            has_browser: false,
                        });
                        add_components(cp, depth + 1, c, procs, children, cand, mem, out);
                        continue;
                    }
                    let pids = subtree(children, cp);
                    let tree: Vec<&Proc> = pids.iter().map(|x| &procs[x]).collect();
                    let has_browser = tree.iter().any(|p| is_browser(p));
                    let (label, category) = describe_component(cp_proc, &tree, cand);
                    out.push(Component {
                        pid: cp,
                        start_ticks: cp_proc.start_ticks,
                        label,
                        category: if has_browser && category == "process" { "browser" } else { category },
                        proc_count: pids.len(),
                        pss_kb: pids.iter().map(|x| mem[x].pss_kb).sum(),
                        rss_kb: tree.iter().map(|p| p.rss_kb).sum(),
                        cpu_pct: tree.iter().map(|p| p.cpu_pct).sum(),
                        has_browser,
                    });
                }
            }
            add_components(pid, 0, c, procs, children, &cand, &mem, &mut components);
            components.sort_by_key(|c| std::cmp::Reverse(c.pss_kb));

            let self_mem = mem[&pid];
            let block = find_block(pid);
            let app = match block {
                Some(b) if b.app.as_deref().is_some_and(|a| !a.is_empty()) && b.app_pid == Some(pid) => b.app.clone().unwrap(),
                _ => c.app.clone(),
            };
            let sig = c.sig.or_else(|| find_sig(&app));

            let pss_kb = sum_i(&tree_pids, &|_, m| m.pss_kb);
            let cpu_pct = sum_f(&tree_pids, &|p| p.cpu_pct);

            let hist = self.histories.entry(key.clone()).or_default();
            hist.push(HistPoint { t: now, mem: pss_kb, cpu: cpu_pct });
            if hist.len() > HISTORY_MAX {
                hist.remove(0);
            }
            let hist = hist.clone();

            let rex = block.map(|b| {
                let other_owner = b.app_pid.is_some_and(|ap| ap != 0 && ap != pid && !tree_pids.contains(&ap));
                let mut block = b.clone();
                if other_owner {
                    // status belongs to another program in this block
                    block.app = None;
                    block.app_state = None;
                    block.app_msg = None;
                    block.app_updated_at = None;
                }
                AgentRex { block, in_rex: true }
            });

            let parent = procs.get(&root.ppid);
            let cmd = root.cmdline();
            // The agent's own working directory; Rex's (cached) foreground cwd is only a fallback.
            let cwd = Some(read_cwd(pid)).filter(|s| !s.is_empty()).or_else(|| block.map(|b| b.cwd.clone())).unwrap_or_default();
            agents.push(Agent {
                key,
                pid,
                start_ticks: root.start_ticks,
                app_name: app_name(&app),
                app,
                kind: sig.map(|s| s.kind).unwrap_or("agent"),
                cmd: if cmd.is_empty() { root.comm.clone() } else { cmd },
                cwd,
                started_at: started_at_ms(root),
                pss_kb,
                rss_kb: sum_i(&tree_pids, &|p, _| p.rss_kb),
                swap_kb: sum_i(&tree_pids, &|_, m| m.swap_kb),
                cpu_pct,
                proc_count: tree_pids.len(),
                threads: sum_i(&tree_pids, &|p, _| p.threads),
                self_: SelfStats {
                    pss_kb: self_mem.pss_kb,
                    anon_kb: self_mem.anon_kb,
                    rss_kb: root.rss_kb,
                    cpu_pct: root.cpu_pct,
                    swap_kb: self_mem.swap_kb,
                },
                components,
                rex,
                host: if c.is_service() { None } else { find_host(pid) },
                parent_desc: parent.map(|p| format!("{} (pid {})", p.comm, p.pid)).unwrap_or_default(),
                hints: vec![],
                growth_kb_per_min: growth(&hist),
                history: hist,
                tree_pids,
            });
        }

        self.histories.retain(|k, _| seen.contains(k));

        for a in agents.iter_mut() {
            a.hints = analyze(a);
        }
        agents.sort_by_key(|a| std::cmp::Reverse(a.pss_kb));
        agents
    }

    pub fn tree_rows(&mut self, agent: &Agent, procs: &ProcTable) -> Vec<ProcRow> {
        let set: HashSet<i32> = agent.tree_pids.iter().copied().collect();
        let mut kids: HashMap<i32, Vec<i32>> = HashMap::new();
        for &pid in &agent.tree_pids {
            if let Some(p) = procs.get(&pid) {
                if pid != agent.pid {
                    kids.entry(p.ppid).or_default().push(pid);
                }
            }
        }
        let mut rows = vec![];
        let mut stack: Vec<(i32, usize)> = vec![(agent.pid, 0)];
        while let Some((pid, depth)) = stack.pop() {
            let Some(p) = procs.get(&pid) else { continue };
            if !set.contains(&pid) {
                continue;
            }
            let m = self.mem.get(p, false);
            let cmd = take_chars(&p.cmdline(), 400);
            rows.push(ProcRow {
                pid,
                ppid: p.ppid,
                depth,
                name: p.comm.clone(),
                cmd: if cmd.is_empty() { format!("[{}]", p.comm) } else { cmd },
                cpu_pct: p.cpu_pct,
                rss_kb: p.rss_kb,
                pss_kb: m.pss_kb,
                anon_kb: m.anon_kb,
                swap_kb: m.swap_kb,
                threads: p.threads,
            });
            let mut ks = kids.get(&pid).cloned().unwrap_or_default();
            // Largest RSS first; pushed in reverse so the stack pops them in order.
            ks.sort_by(|a, b| {
                let r = |x: &i32| procs.get(x).map(|p| p.rss_kb).unwrap_or(0);
                r(b).cmp(&r(a))
            });
            for k in ks.into_iter().rev() {
                stack.push((k, depth + 1));
            }
        }
        rows
    }
}

// ---------------------------------------------------------------- describe

fn is_browser(p: &Proc) -> bool {
    BROWSER_COMM.is_match(&p.comm) || BROWSER_EXE.is_match(&p.exe)
}

fn pkg_from_runner(argv: &[String]) -> Option<String> {
    // npm exec X | npx [-y] X | pnpm dlx X | bunx X | uvx X | uv tool run X | pipx run X | docker run ... image
    let j = argv.join(" ");
    let m = RUNNER.captures(&j).or_else(|| DOCKER.captures(&j))?;
    let pkg = PKG_VERSION.replace(&m[1], "").into_owned();
    // Drop the npm scope when the rest names an MCP server: "@acme/foo-mcp" -> "foo-mcp".
    if let Some(rest) = pkg.strip_prefix('@') {
        if let Some((_, after)) = rest.split_once('/') {
            if after.contains("mcp") {
                return Some(after.to_string());
            }
        }
    }
    Some(pkg)
}

fn describe_component(p: &Proc, tree: &[&Proc], cand: &HashMap<i32, Cand>) -> (String, &'static str) {
    if let Some(nested) = tree.iter().find(|t| cand.contains_key(&t.pid)) {
        let app = &cand[&nested.pid].app;
        let name = find_sig(app).map(|s| s.name.to_string()).unwrap_or_else(|| nested.comm.clone());
        return (format!("Sub-agent: {name}"), "subagent");
    }

    let cmd = p.cmdline();
    let pkg = pkg_from_runner(&p.argv);
    // Prefer the most descriptive name in the subtree (e.g. "npm exec" -> "crw-mcp").
    let mcp_proc = tree.iter().find(|t| MCP.is_match(&t.cmdline()));
    if pkg.is_some() || mcp_proc.is_some() || MCP.is_match(&cmd) {
        let mut name = pkg.unwrap_or_default();
        if !MCP.is_match(&name) {
            if let Some(mp) = mcp_proc {
                if let Some(arg) = mp.argv.iter().map(|a| basename(a)).find(|a| MCP.is_match(a)) {
                    name = SCRIPT_EXT.replace(arg, "").into_owned();
                }
            }
        }
        if !name.is_empty() {
            return (format!("MCP: {name}"), "mcp");
        }
        if let Some(mp) = mcp_proc {
            return (format!("MCP: {}", mp.comm), "mcp");
        }
    }
    if LSP.is_match(&cmd) {
        let n = p.argv.iter().map(|a| basename(a)).find(|a| LSP.is_match(a)).unwrap_or(&p.comm);
        return (format!("LSP: {n}"), "lsp");
    }
    if SHELLS.is_match(&p.comm) {
        let raw_all = p.argv.get(1..).unwrap_or(&[]).join(" ");
        let raw = DASH_C.replace(&raw_all, "");
        let body = if let Some(c) = EVAL_SQ.captures(&raw) {
            c[1].replace(r"'\''", "'")
        } else if let Some(c) = EVAL_DQ.captures(&raw) {
            c[1].replace(r"'\''", "'")
        } else {
            raw.into_owned()
        };
        let c = WS.replace_all(&body, " ").trim().to_string();
        let c = take_chars(&c, 70);
        return (format!("Shell: {}", if c.is_empty() { p.comm.clone() } else { c }), "shell");
    }
    if is_browser(p) {
        return (format!("Browser: {}", p.comm), "browser");
    }
    let interp_path = if !p.exe.is_empty() { p.exe.as_str() } else { p.argv.first().map(|s| s.as_str()).unwrap_or("") };
    let script = if is_interpreter(interp_path) { p.argv.get(1..).unwrap_or(&[]).iter().find(|a| !a.starts_with('-')) } else { None };
    let exe_name = p.argv.first().map(|a| basename(a).to_string()).unwrap_or_else(|| p.comm.clone());
    let label = match script {
        Some(s) => format!("{}: {}", p.comm, basename(s)),
        None => {
            let mut parts = vec![exe_name];
            parts.extend(p.argv.get(1..).unwrap_or(&[]).iter().cloned());
            take_chars(&parts.join(" "), 70)
        }
    };
    (if label.is_empty() { p.comm.clone() } else { label }, "process")
}

// ---------------------------------------------------------------- analysis

fn growth(h: &[HistPoint]) -> Option<f64> {
    // Least-squares slope over the last ~5 min; None until we have >= 60s of data.
    let cutoff = now_ms() - 5.0 * 60_000.0;
    let pts: Vec<&HistPoint> = h.iter().filter(|x| x.t >= cutoff).collect();
    if pts.len() < 8 || pts[pts.len() - 1].t - pts[0].t < 60_000.0 {
        return None;
    }
    let t0 = pts[0].t;
    let n = pts.len() as f64;
    let (mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0);
    for p in &pts {
        let x = (p.t - t0) / 60_000.0;
        let y = p.mem as f64;
        sx += x;
        sy += y;
        sxx += x * x;
        sxy += x * y;
    }
    let d = n * sxx - sx * sx;
    if d != 0.0 {
        Some((n * sxy - sx * sy) / d)
    } else {
        None
    }
}

pub fn fmt_kb(kb: f64) -> String {
    if kb >= 1024.0 * 1024.0 {
        format!("{:.2} GB", kb / 1024.0 / 1024.0)
    } else if kb >= 1024.0 {
        format!("{} MB", (kb / 1024.0).round())
    } else {
        format!("{kb} KB")
    }
}

fn ago(ms: f64) -> String {
    let s = ((now_ms() - ms) / 1000.0).max(0.0);
    if s < 90.0 {
        format!("{}s", s.round())
    } else if s < 5400.0 {
        format!("{} min", (s / 60.0).round())
    } else if s < 172800.0 {
        format!("{:.1} h", s / 3600.0)
    } else {
        format!("{:.1} days", s / 86400.0)
    }
}

fn pct(x: f64) -> i64 {
    (x * 100.0).round() as i64
}

fn hint(level: &'static str, text: String) -> Hint {
    Hint { level, text }
}

fn analyze(a: &Agent) -> Vec<Hint> {
    let mut h = vec![];
    let total = if a.pss_kb != 0 { a.pss_kb } else { 1 } as f64;
    let child_kb = total - a.self_.pss_kb as f64;

    if child_kb / total > 0.5 && !a.components.is_empty() {
        h.push(hint(
            "info",
            format!(
                "{}% of this agent's memory ({}) is in {} child processes, not the agent itself.",
                pct(child_kb / total),
                fmt_kb(child_kb),
                a.proc_count as i64 - 1
            ),
        ));
    }

    for c in a.components.iter().take(3) {
        let share = c.pss_kb as f64 / total;
        if share < 0.2 || c.pss_kb < 100 * 1024 {
            continue;
        }
        let kb = fmt_kb(c.pss_kb as f64);
        let text = if c.has_browser && c.category != "mcp" {
            ("warning", format!("{} includes a browser: {} processes, {kb} ({}%).", c.label, c.proc_count, pct(share)))
        } else if c.has_browser {
            ("warning", format!(
                "{} is running a headless browser: {} processes, {kb} ({}%). Every agent that loads this MCP server starts its own browser. Disable the server in sessions that don't need it, or kill just this component.",
                c.label, c.proc_count, pct(share)
            ))
        } else if c.category == "mcp" {
            ("info", format!("{} uses {kb} ({}%).", c.label, pct(share)))
        } else if c.category == "lsp" {
            ("info", format!("{} (a language server indexing {}) uses {kb}.", c.label, if a.cwd.is_empty() { "the project" } else { &a.cwd }))
        } else if c.category == "shell" {
            ("warning", format!("A tool command is still running and using {kb}: {}", c.label.strip_prefix("Shell: ").unwrap_or(&c.label)))
        } else if c.category == "subagent" {
            ("info", format!("{} runs inside this agent and uses {kb}.", c.label))
        } else {
            ("info", format!("Child \"{}\" uses {kb} ({}%).", c.label, pct(share)))
        };
        h.push(hint(text.0, text.1));
    }

    if a.self_.anon_kb > 700 * 1024 {
        h.push(hint(
            "warning",
            format!(
                "The {} process holds {} of heap. This usually means a long conversation, large tool outputs, or many open files in context. Compacting the conversation or starting a fresh session frees it.",
                a.app_name,
                fmt_kb(a.self_.anon_kb as f64)
            ),
        ));
    }

    if let Some(g) = a.growth_kb_per_min.filter(|&g| g > 3.0 * 1024.0) {
        h.push(hint("serious", format!("Memory is growing by about {} per minute over the last few minutes.", fmt_kb(g))));
    }

    if a.swap_kb > 100 * 1024 {
        h.push(hint("warning", format!("{} of this agent has been swapped to disk, so the system is short on RAM.", fmt_kb(a.swap_kb as f64))));
    }

    let st = a.rex.as_ref().and_then(|r| r.block.app_state.as_deref()).filter(|s| !s.is_empty());
    if let Some(st) = st.filter(|&s| s != "working") {
        if let Some(since) = a.rex.as_ref().and_then(|r| r.block.app_updated_at.as_deref()).and_then(parse_iso_ms) {
            if now_ms() - since > 30.0 * 60_000.0 && a.pss_kb > 150 * 1024 {
                h.push(hint(
                    "serious",
                    format!(
                        "This agent has been {st} for {} and is still holding {}. If you're finished with it, closing it frees that memory.",
                        ago(since),
                        fmt_kb(a.pss_kb as f64)
                    ),
                ));
            }
        }
    }

    if a.cpu_pct > 80.0 && st != Some("working") {
        h.push(hint(
            "serious",
            format!(
                "Using {}% CPU even though Rex reports it as {}. A child process may be stuck.",
                a.cpu_pct.round(),
                st.unwrap_or("not working")
            ),
        ));
    }

    if let Some(host) = &a.host {
        h.push(hint("info", format!("Started and managed by {host}, so it's never auto-closed.")));
    } else if a.rex.is_none() && a.kind == "agent" {
        h.push(hint(
            "info",
            format!("Not running in a Rex block. It was started by {}.", if a.parent_desc.is_empty() { "an unknown parent" } else { &a.parent_desc }),
        ));
    }
    h
}

pub fn global_insights(all: &[Agent], sys: &SystemMem) -> Vec<Hint> {
    let agents: Vec<&Agent> = all.iter().filter(|a| a.kind != "service").collect();
    let mut out = vec![];
    let total = sys.total_kb.max(1) as f64;
    let avail_pct = sys.avail_kb as f64 / total;
    if avail_pct < 0.1 {
        out.push(hint(
            "critical",
            format!("Memory is very low: only {} is available ({}%).", fmt_kb(sys.avail_kb as f64), pct(avail_pct)),
        ));
    }
    if sys.swap_total_kb != 0 && (sys.swap_free_kb as f64 / sys.swap_total_kb as f64) < 0.1 {
        out.push(hint(
            "serious",
            format!(
                "Swap is {}% full, so the system will slow down or start killing processes.",
                pct(1.0 - sys.swap_free_kb as f64 / sys.swap_total_kb as f64)
            ),
        ));
    }

    let agent_total: i64 = agents.iter().map(|a| a.pss_kb).sum();
    if agent_total != 0 {
        out.push(hint(
            "info",
            format!(
                "{} {} {} together, {}% of RAM.",
                agents.len(),
                if agents.len() == 1 { "agent uses" } else { "agents use" },
                fmt_kb(agent_total as f64),
                pct(agent_total as f64 / total)
            ),
        ));
    }

    // Duplicate MCP servers across agents (kept in first-seen order before sorting, like a JS Map).
    let mut groups: Vec<(String, usize, i64, bool)> = vec![];
    for a in &agents {
        for c in &a.components {
            if c.category == "mcp" || c.category == "lsp" {
                match groups.iter_mut().find(|g| g.0 == c.label) {
                    Some(g) => {
                        g.1 += 1;
                        g.2 += c.pss_kb;
                        g.3 |= c.has_browser;
                    }
                    None => groups.push((c.label.clone(), 1, c.pss_kb, c.has_browser)),
                }
            }
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.2));
    for (label, n, kb, browser) in groups {
        if n >= 2 && kb > 200 * 1024 {
            out.push(hint(
                if kb > 1024 * 1024 { "serious" } else { "warning" },
                format!(
                    "{label} is running {n} separate copies, one per agent, using {} in total{}.",
                    fmt_kb(kb as f64),
                    if browser { ", each with its own headless browser" } else { "" }
                ),
            ));
        }
    }

    let now = now_ms();
    let idle: Vec<&Agent> = agents
        .iter()
        .copied()
        .filter(|a| {
            let Some(r) = &a.rex else { return false };
            let st = r.block.app_state.as_deref().unwrap_or("");
            !st.is_empty()
                && st != "working"
                && r.block.app_updated_at.as_deref().and_then(parse_iso_ms).is_some_and(|t| now - t > 30.0 * 60_000.0)
        })
        .collect();
    if !idle.is_empty() {
        let kb: i64 = idle.iter().map(|a| a.pss_kb).sum();
        out.push(hint(
            "warning",
            format!("{} agents have been idle for over 30 min and hold {}. Closing them would free that memory.", idle.len(), fmt_kb(kb as f64)),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: i32, ppid: i32, comm: &str, argv: &[&str], exe: &str) -> Proc {
        Proc {
            pid,
            ppid,
            comm: comm.into(),
            state: "S".into(),
            start_ticks: 100 + pid as u64,
            cpu_ticks: 0,
            rss_kb: 1000,
            threads: 1,
            uid: my_uid(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            exe: exe.into(),
            cpu_pct: 0.0,
        }
    }

    #[test]
    fn signatures() {
        let c = proc(10, 1, "claude", &["claude"], "/home/u/.local/share/claude/versions/2.1/claude");
        assert_eq!(match_sig(&c).unwrap().id, "claude-code");
        let g = proc(11, 1, "node", &["node", "/usr/lib/node_modules/@google/gemini-cli/dist/index.js"], "/usr/bin/node");
        assert_eq!(match_sig(&g).unwrap().id, "gemini");
        let a = proc(12, 1, "python3", &["python3", "-m", "aider"], "/usr/bin/python3.12");
        assert_eq!(match_sig(&a).unwrap().id, "aider");
        let deleted = proc(13, 1, "opencode", &["x"], "/tmp/opencode (deleted)");
        assert_eq!(match_sig(&deleted).unwrap().id, "opencode");
        assert!(match_sig(&proc(14, 1, "vim", &["vim"], "/usr/bin/vim")).is_none());
        let agy = proc(15, 1, "agy", &["agy"], "/home/u/.local/bin/agy");
        assert_eq!(match_sig(&agy).unwrap().id, "antigravity");
        let copilot = proc(16, 1, "copilot", &["copilot"], "/home/u/.local/bin/copilot");
        assert_eq!(match_sig(&copilot).unwrap().id, "copilot");
        let kiro = proc(17, 1, "kiro-cli", &["kiro-cli", "chat"], "/home/u/.local/bin/kiro-cli");
        assert_eq!(match_sig(&kiro).unwrap().id, "kiro");
        let probe = proc(18, 1, "kiro-cli", &["kiro-cli", "acp", "--agent-engine=v3"], "/home/u/.local/bin/kiro-cli");
        assert!(match_sig(&probe).is_none());
    }

    #[test]
    fn codex_signature_matches_native_and_npm_launchers() {
        let script = "/usr/lib/node_modules/@openai/codex/bin/codex.js";
        let native = proc(19, 1, "codex", &["codex", "resume"], "/usr/bin/codex");
        let npm = proc(20, 1, "node", &["node", script], "/usr/bin/node");
        let shell = proc(21, 1, "bash", &["bash", "-c", "ls /usr/lib/node_modules/@openai/codex"], "/usr/bin/bash");
        assert_eq!(match_sig(&native).unwrap().id, "codex");
        assert_eq!(match_sig(&npm).unwrap().id, "codex");
        assert!(match_sig(&shell).is_none());
    }

    #[test]
    fn t3_agents_get_their_own_row() {
        // PIDs above the kernel's maximum, so nothing real is read from /proc.
        const B: i32 = 1_000_000_000;
        let t3 = "/home/u/.t3/runtime/versions/0.1.15/t3";
        let table: ProcTable = [
            proc(B, 1, "t3", &[t3, "__service-launcher"], t3),
            proc(B + 1, B, "t3", &[t3, "serve"], t3),
            proc(B + 2, B + 1, "codex", &["codex", "app-server"], "/usr/bin/codex"),
            proc(B + 3, B + 2, "node", &["node", "/x/foo-mcp.js"], "/usr/bin/node"),
            proc(B + 4, B + 1, "cloudflared", &["cloudflared"], "/home/u/.t3/tools/cloudflared"),
            proc(B + 5, 1, "claude", &["claude"], "/usr/bin/claude"),
        ]
        .into_iter()
        .map(|p| (p.pid, p))
        .collect();
        let agents = Builder::default().build_agents(&table, &[]);
        assert_eq!(agents.len(), 3);
        let get = |app: &str| agents.iter().find(|a| a.app == app).unwrap();
        let sorted = |a: &Agent| {
            let mut v = a.tree_pids.clone();
            v.sort();
            v
        };

        let service = get(T3);
        assert_eq!((service.pid, service.kind, service.host.as_deref()), (B, "service", None));
        assert_eq!(sorted(service), [B, B + 1, B + 4]); // the agent isn't counted twice
        assert!(service.components.iter().all(|c| c.category != "subagent"));

        let codex = get("codex");
        assert_eq!(codex.host.as_deref(), Some("T3 Code"));
        assert_eq!(sorted(codex), [B + 2, B + 3]);
        assert_eq!(get("claude-code").host, None);
    }

    #[test]
    fn t3_cgroup() {
        assert!(is_t3_cgroup("0::/user.slice/user@1000.service/app.slice/t3code.service\n"));
        assert!(is_t3_cgroup("0::/user.slice/app.slice/t3code.service/child\n"));
        assert!(!is_t3_cgroup("0::/user.slice/user@1000.service/app.slice/rex.service\n"));
    }

    #[test]
    fn runner_packages() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(pkg_from_runner(&v("npm exec -y @acme/browser-mcp@latest")).as_deref(), Some("browser-mcp"));
        assert_eq!(pkg_from_runner(&v("npx -y @scope/tool@1.2.3")).as_deref(), Some("@scope/tool"));
        assert_eq!(pkg_from_runner(&v("uvx --from git+x mcp-server-fetch")).as_deref(), Some("mcp-server-fetch"));
        assert_eq!(pkg_from_runner(&v("node index.js")), None);
    }

    #[test]
    fn components() {
        let cand = HashMap::new();
        let sh = proc(20, 10, "zsh", &["/bin/zsh", "-c", "source x && eval 'cargo build  --release' < /dev/null"], "/bin/zsh");
        assert_eq!(describe_component(&sh, &[&sh], &cand), ("Shell: cargo build --release".into(), "shell"));
        let mcp = proc(21, 10, "node", &["node", "/x/crw-mcp.js"], "/usr/bin/node");
        assert_eq!(describe_component(&mcp, &[&mcp], &cand), ("MCP: crw-mcp".into(), "mcp"));
        let lsp = proc(22, 10, "node", &["node", "/x/typescript-language-server", "--stdio"], "/usr/bin/node");
        assert_eq!(describe_component(&lsp, &[&lsp], &cand).1, "lsp");
        let other = proc(23, 10, "node", &["node", "--foo", "/x/server.js"], "/usr/bin/node");
        assert_eq!(describe_component(&other, &[&other], &cand).0, "node: server.js");
    }

    #[test]
    fn format() {
        assert_eq!(fmt_kb(512.0), "512 KB");
        assert_eq!(fmt_kb(2048.0), "2 MB");
        assert_eq!(fmt_kb(3.0 * 1024.0 * 1024.0), "3.00 GB");
    }
}
