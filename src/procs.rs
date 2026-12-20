// Linux /proc scanner: process table, CPU deltas, and per-process memory detail.
use crate::util::{now_ms, random};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::sync::OnceLock;
use std::time::Instant;

pub const CLK_TCK: f64 = 100.0; // getconf CLK_TCK on Linux x86_64/arm64
pub const PAGE_KB: i64 = 4; // 4 KiB pages

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub comm: String,
    pub state: String,
    pub start_ticks: u64, // starttime in clock ticks since boot (pid-reuse guard)
    pub cpu_ticks: u64,   // utime + stime
    pub rss_kb: i64,
    pub threads: i64,
    pub uid: i64,
    pub argv: Vec<String>,
    pub exe: String,
    pub cpu_pct: f64, // filled by sampler (100 = one full core)
}

impl Proc {
    pub fn cmdline(&self) -> String {
        self.argv.join(" ")
    }
}

pub type ProcTable = BTreeMap<i32, Proc>;

#[derive(Clone, Copy, Debug, Default)]
pub struct MemDetail {
    pub pss_kb: i64,
    pub anon_kb: i64, // Pss_Anon (heap/stack - the "real" growth signal)
    #[allow(dead_code)]
    pub file_kb: i64,
    pub swap_kb: i64,
}

fn read(p: &str) -> Option<String> {
    fs::read(p).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Value of a `Key:   123 kB` line in /proc files like meminfo and smaps_rollup.
fn field_kb(txt: &str, key: &str) -> Option<i64> {
    txt.lines().find_map(|l| {
        let rest = l.strip_prefix(key)?.strip_prefix(':')?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

pub fn boot_time() -> f64 {
    static BT: OnceLock<f64> = OnceLock::new();
    *BT.get_or_init(|| {
        read("/proc/stat")
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ").and_then(|v| v.trim().parse().ok())))
            .unwrap_or(0.0)
    })
}

pub fn started_at_ms(p: &Proc) -> f64 {
    (boot_time() + p.start_ticks as f64 / CLK_TCK) * 1000.0
}

pub fn my_uid() -> i64 {
    unsafe { libc::getuid() as i64 }
}

/// Fields after `comm` in /proc/<pid>/stat: index 0 is field 3 (state), field N is index N-3.
fn stat_fields(stat: &str) -> Option<(String, Vec<&str>)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat[open + 1..close].to_string();
    let f = stat.get(close + 2..)?.split(' ').collect();
    Some((comm, f))
}

fn read_proc(pid: i32) -> Option<Proc> {
    let stat = read(&format!("/proc/{pid}/stat"))?;
    let (comm, f) = stat_fields(&stat)?;
    let n = |i: usize| -> u64 { f.get(i).and_then(|x| x.parse().ok()).unwrap_or(0) };
    let argv = read(&format!("/proc/{pid}/cmdline"))
        .map(|c| c.split('\0').filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    let exe = fs::read_link(format!("/proc/{pid}/exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let uid = read(&format!("/proc/{pid}/status"))
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("Uid:").and_then(|r| r.split_whitespace().next()?.parse().ok())))
        .unwrap_or(-1);
    Some(Proc {
        pid,
        ppid: f.get(1).and_then(|x| x.parse().ok()).unwrap_or(0),
        comm,
        state: f.first().map(|s| s.to_string()).unwrap_or_default(),
        cpu_ticks: n(11) + n(12),
        threads: n(17) as i64,
        start_ticks: n(19),
        rss_kb: n(21) as i64 * PAGE_KB,
        uid,
        argv,
        exe,
        cpu_pct: 0.0,
    })
}

pub fn scan_all() -> ProcTable {
    let mut out = ProcTable::new();
    let Ok(dir) = fs::read_dir("/proc") else { return out };
    for e in dir.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        if let Some(p) = read_proc(pid) {
            out.insert(p.pid, p);
        }
    }
    out
}

/// CPU% sampler: remembers previous tick counts keyed by pid+start time.
#[derive(Default)]
pub struct CpuSampler {
    prev: HashMap<(i32, u64), u64>,
    prev_at: Option<Instant>,
}

impl CpuSampler {
    pub fn apply(&mut self, procs: &mut ProcTable) {
        let now = Instant::now();
        let dt = self.prev_at.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(0.0);
        let mut next = HashMap::with_capacity(procs.len());
        for p in procs.values_mut() {
            let key = (p.pid, p.start_ticks);
            next.insert(key, p.cpu_ticks);
            if let Some(&before) = self.prev.get(&key) {
                if dt > 0.0 {
                    p.cpu_pct = (p.cpu_ticks.saturating_sub(before)) as f64 / CLK_TCK / dt * 100.0;
                }
            }
        }
        self.prev = next;
        self.prev_at = Some(now);
    }
}

/// PSS-based memory (fair share of shared pages; avoids double counting Chrome etc).
/// smaps_rollup is the expensive part of a sample (the kernel walks every mapping),
/// so it's cached per process for a few seconds. Agent root processes are always fresh.
/// TTLs are jittered (5-12s) so refreshes spread across samples instead of spiking together.
#[derive(Default)]
pub struct MemCache {
    map: HashMap<(i32, u64), (f64, MemDetail)>,
}

const MEM_TTL_MS: f64 = 5000.0;

impl MemCache {
    pub fn get(&mut self, p: &Proc, fresh: bool) -> MemDetail {
        let key = (p.pid, p.start_ticks);
        let now = now_ms();
        if let Some((exp, d)) = self.map.get(&key) {
            if !fresh && now < *exp {
                return *d;
            }
        }
        let d = read_mem_detail(p);
        self.map.insert(key, (now + MEM_TTL_MS + random() * 7000.0, d));
        if self.map.len() > 3000 {
            self.map.retain(|_, (exp, _)| now - *exp <= 30_000.0);
        }
        d
    }
}

fn read_mem_detail(p: &Proc) -> MemDetail {
    let txt = if p.uid == my_uid() { read(&format!("/proc/{}/smaps_rollup", p.pid)) } else { None };
    let Some(txt) = txt else {
        return MemDetail { pss_kb: p.rss_kb, ..Default::default() };
    };
    let get = |k: &str| field_kb(&txt, k).unwrap_or(0);
    let swap_pss = get("SwapPss");
    MemDetail {
        pss_kb: get("Pss"),
        anon_kb: get("Pss_Anon"),
        file_kb: get("Pss_File"),
        swap_kb: if swap_pss != 0 { swap_pss } else { get("Swap") },
    }
}

pub fn read_cwd(pid: i32) -> String {
    fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

pub fn count_fds(pid: i32) -> i64 {
    fs::read_dir(format!("/proc/{pid}/fd")).map(|d| d.count() as i64).unwrap_or(-1)
}

/// Fresh check straight from /proc (not the 2s-old snapshot): is this exact process still running?
pub fn is_alive(pid: i32, start_ticks: u64) -> bool {
    let Some(st) = read(&format!("/proc/{pid}/stat")) else { return false };
    let Some((_, f)) = stat_fields(&st) else { return false };
    f.first() != Some(&"Z") && f.get(19).and_then(|x| x.parse::<u64>().ok()) == Some(start_ticks)
}

#[derive(Serialize, Clone, Copy, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SystemMem {
    pub total_kb: i64,
    pub avail_kb: i64,
    pub swap_total_kb: i64,
    pub swap_free_kb: i64,
    pub cpus: i64,
    pub load1: f64,
}

pub fn system_mem() -> SystemMem {
    let mi = read("/proc/meminfo").unwrap_or_default();
    let g = |k: &str| field_kb(&mi, k).unwrap_or(0);
    let cpus = read("/proc/stat")
        .map(|s| {
            s.lines()
                .filter(|l| l.strip_prefix("cpu").is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit())))
                .count() as i64
        })
        .filter(|&n| n > 0)
        .unwrap_or(1);
    let load1 = read("/proc/loadavg")
        .and_then(|s| s.split(' ').next().and_then(|x| x.parse().ok()))
        .unwrap_or(0.0);
    SystemMem {
        total_kb: g("MemTotal"),
        avail_kb: g("MemAvailable"),
        swap_total_kb: g("SwapTotal"),
        swap_free_kb: g("SwapFree"),
        cpus,
        load1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_self() {
        let me = std::process::id() as i32;
        let p = read_proc(me).expect("own /proc entry");
        assert_eq!(p.pid, me);
        assert!(p.rss_kb > 0);
        assert!(is_alive(me, p.start_ticks));
        assert!(!is_alive(me, p.start_ticks + 1));
        let mut c = MemCache::default();
        assert!(c.get(&p, true).pss_kb > 0);
    }

    #[test]
    fn comm_with_parens() {
        let (comm, f) = stat_fields("42 (a (b) c) S 1 2 3").unwrap();
        assert_eq!(comm, "a (b) c");
        assert_eq!(f[0], "S");
        assert_eq!(f[1], "1");
    }
}

#[cfg(test)]
mod bench {
    #[test]
    #[ignore]
    fn time_scan() {
        use std::time::Instant;
        for _ in 0..3 {
            let t = Instant::now();
            let procs = super::scan_all();
            let scan = t.elapsed();
            let t = Instant::now();
            let mut c = super::MemCache::default();
            let mine: Vec<_> = procs.values().filter(|p| p.uid == super::my_uid()).collect();
            for p in &mine { c.get(p, true); }
            eprintln!("procs={} scan={:?} smaps(all {} own)={:?}", procs.len(), scan, mine.len(), t.elapsed());
        }
    }
}
