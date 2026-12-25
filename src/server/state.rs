use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap, VecDeque},
};

use tokio::sync::{mpsc::UnboundedSender, watch};

use super::{
    advisor::{self, Advisor, GroupInput, LiveGroup, LivePressure, Run},
    db::{Db, EntryRow, GroupRow, HistStats, HistoryRow},
    pressure::{Pressure, Stalls},
    runstats::{Concurrency, Span, concurrency, job_key},
};
use crate::{
    proto::{
        AuditEntry, ConfigItem, Dashboard, EntryStatus, GroupStatus, KickReason, LoadSample, Resp,
        Suggestion, SuggestionEvent,
    },
    util::{count_f64, fmt_duration, now_ms, one_line, parse_duration, percent, valid_group},
};

pub type Tx = UnboundedSender<Resp>;

pub const SETTINGS: [(&str, u64); 4] = [
    ("server.reclaim_window", 30_000),
    ("cli.retry_window", 300_000),
    ("server.kick_grace", 10_000),
    ("server.retention", 30 * 86_400_000),
];

const WINDOW_MS: u64 = 5 * 60_000;
const AUDIT_KEEP: usize = 200;
const DASHBOARD_AUDIT: usize = 100;
const TOAST_MS: u64 = 4_000;
const NO_CONNECTION: u64 = u64::MAX;

pub struct NewEntry {
    pub id: String,
    pub group: String,
    pub command: String,
    pub cwd: String,
    pub cli_pid: u32,
    pub running: bool,
    pub child_pid: Option<u32>,
    pub enqueued_ms: u64,
    pub started_ms: Option<u64>,
}

pub struct Entry {
    pub id: String,
    pub group: String,
    pub seq: i64,
    pub command: String,
    pub cwd: String,
    pub cli_pid: u32,
    pub child_pid: Option<u32>,
    pub running: bool,
    pub enqueued_ms: u64,
    pub started_ms: Option<u64>,
    pub owner: Option<Tx>,
    pub conn: u64,
    pub reclaim_deadline: Option<u64>,
    pub last_position_sent: Option<(usize, u32, usize)>,
    pub kicked: Option<KickReason>,
    pub cpu: Option<f64>,
    pub rss: Option<u64>,
    pub cpu_sum: f64,
    pub samples: u32,
    pub max_rss: u64,
    /// Group `max` when the run was granted; unknown for runs restored after a restart.
    pub limit_at_start: Option<u32>,
    /// Latest `(ts, counters)` sample when the run was granted.
    pub start_pressure: Option<(u64, Pressure)>,
    pub sys_mem_peak: Option<u64>,
    pub mem_level_max: Option<u8>,
    /// CPU time of the child and its reaped descendants, reported by the CLI at exit.
    pub cpu_ms: Option<u64>,
}

impl Entry {
    fn new(
        e: NewEntry,
        seq: i64,
        conn: u64,
        owner: Option<Tx>,
        reclaim_deadline: Option<u64>,
    ) -> Self {
        Entry {
            id: e.id,
            group: e.group,
            seq,
            command: e.command,
            cwd: e.cwd,
            cli_pid: e.cli_pid,
            child_pid: e.child_pid,
            running: e.running,
            enqueued_ms: e.enqueued_ms,
            started_ms: e.started_ms,
            owner,
            conn,
            reclaim_deadline,
            last_position_sent: None,
            kicked: None,
            cpu: None,
            rss: None,
            cpu_sum: 0.0,
            samples: 0,
            max_rss: 0,
            limit_at_start: None,
            start_pressure: None,
            sys_mem_peak: None,
            mem_level_max: None,
            cpu_ms: None,
        }
    }

    fn row(&self) -> EntryRow {
        EntryRow {
            id: self.id.clone(),
            group: self.group.clone(),
            seq: self.seq,
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            cli_pid: self.cli_pid,
            child_pid: self.child_pid,
            running: self.running,
            enqueued_ms: self.enqueued_ms,
            started_ms: self.started_ms,
        }
    }

    fn avg_cpu(&self) -> Option<f64> {
        (self.samples > 0).then(|| self.cpu_sum / f64::from(self.samples))
    }
}

#[derive(Default)]
pub struct Group {
    pub max: u32,
    pub max_runtime_ms: Option<u64>,
    pub last_used_ms: u64,
    pub waiting: Vec<String>,
    pub hist: HistStats,
    /// The limit is deliberate: never suggest changing it.
    pub pinned: bool,
}

impl Group {
    fn new(max: u32, max_runtime_ms: Option<u64>, last_used_ms: u64) -> Self {
        Group {
            max,
            max_runtime_ms,
            last_used_ms,
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy)]
enum GroupChange {
    Max(u32),
    Runtime(Option<u64>),
    Pinned(bool),
}

pub struct SysSample {
    pub ts: u64,
    pub cpu: f64,
    pub mem: f64,
    /// Bytes in use: total minus available.
    pub mem_used: u64,
    pub swap: u64,
    pub pressure: Pressure,
}

pub struct State {
    pub db: Db,
    pub entries: HashMap<String, Entry>,
    pub groups: BTreeMap<String, Group>,
    settings: BTreeMap<&'static str, u64>,
    advisor: Advisor,
    pub sys: VecDeque<SysSample>,
    pub ncpu: usize,
    pub total_mem: u64,
    pub audit: VecDeque<AuditEntry>,
    pub toast: Option<(String, u64)>,
    pub headless: bool,
    next_conn: u64,
    next_seq: i64,
    pending_sigkills: Vec<(u32, u64)>,
    /// Changes once, to who asked, when the server is told to shut down.
    pub stop: watch::Sender<String>,
}

fn log(headless: bool, msg: &str) {
    if headless {
        eprintln!("tgk: {msg}");
    }
}

fn db_ok<T>(headless: bool, r: rusqlite::Result<T>) -> Option<T> {
    r.map_err(|e| log(headless, &format!("db error: {e}"))).ok()
}

fn signal_process_group(pgid: u32, sig: i32) {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return;
    };
    // SAFETY: no pointer arguments; a vanished group just returns ESRCH.
    unsafe { libc::kill(-pgid, sig) };
}

fn bad_group(name: &str) -> String {
    format!("invalid group `{name}`: use lowercase letters, digits, `-`, `_` (max 64)")
}

fn unknown_key(key: &str) -> String {
    format!(
        "unknown config key `{key}`; valid: {}, group.<name>.max, group.<name>.max_runtime, \
         group.<name>.pinned",
        SETTINGS.map(|(k, _)| k).join(", ")
    )
}

fn average(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / count_f64(values.len()))
}

fn average_u64(values: &[u64]) -> Option<u64> {
    let n = u64::try_from(values.len()).ok().filter(|n| *n > 0)?;
    Some(values.iter().sum::<u64>() / n)
}

pub fn eta_list(
    p50: Option<u64>,
    max: u32,
    running_started: &[u64],
    n: usize,
    now: u64,
) -> Vec<Option<u64>> {
    let Some(p50) = p50.filter(|_| max > 0) else {
        return vec![None; n];
    };
    let max = max as usize;
    let mut slots: BinaryHeap<Reverse<u64>> = running_started
        .iter()
        .map(|s| Reverse(p50.saturating_sub(now.saturating_sub(*s))))
        .collect();
    let idle_slots = max.saturating_sub(slots.len());
    slots.extend(std::iter::repeat_n(Reverse(0), idle_slots));
    let overcommitted = slots.len().saturating_sub(max);
    for _ in 0..overcommitted {
        slots.pop();
    }
    (0..n)
        .map(|_| {
            let Reverse(t) = slots.pop().unwrap_or(Reverse(0));
            slots.push(Reverse(t + p50));
            Some(t)
        })
        .collect()
}

impl State {
    pub fn load(db: Db, headless: bool) -> Self {
        let now = now_ms();
        let mut st = State {
            db,
            entries: HashMap::new(),
            groups: BTreeMap::new(),
            settings: SETTINGS.into_iter().collect(),
            advisor: Advisor::default(),
            sys: VecDeque::new(),
            ncpu: 1,
            total_mem: 0,
            audit: VecDeque::new(),
            toast: None,
            headless,
            next_conn: 0,
            next_seq: 0,
            pending_sigkills: Vec::new(),
            stop: watch::Sender::default(),
        };
        for (k, v) in db_ok(headless, st.db.settings()).unwrap_or_default() {
            if let (Some(slot), Ok(ms)) = (st.settings.get_mut(k.as_str()), parse_duration(&v)) {
                *slot = ms;
            }
        }
        for g in db_ok(headless, st.db.groups()).unwrap_or_default() {
            let mut group = Group::new(g.max, g.max_runtime_ms, g.last_used_ms);
            group.pinned = g.pinned;
            st.groups.insert(g.name, group);
        }
        st.restore_entries(now);
        if let Some(saved) = db_ok(headless, st.db.advisor_state()).flatten() {
            match serde_json::from_str(&saved) {
                Ok(advisor) => st.advisor = advisor,
                Err(e) => st.log(&format!("forgot past suggestions: {e}")),
            }
        }
        if let Some(n) = db_ok(headless, st.db.backfill()).filter(|n| *n > 0) {
            st.log(&format!("backfilled run statistics for {n} history rows"));
        }
        st.audit = db_ok(headless, st.db.recent_audit(AUDIT_KEEP))
            .unwrap_or_default()
            .into();
        st.prune(now);
        st.refresh_hist(now);
        st
    }

    fn restore_entries(&mut self, now: u64) {
        let reclaim = self.setting("server.reclaim_window");
        let rows = db_ok(self.headless, self.db.entries()).unwrap_or_default();
        if !rows.is_empty() {
            self.log(&format!(
                "restored {} queue entries; owners have {} to reattach",
                rows.len(),
                fmt_duration(reclaim)
            ));
        }
        for r in rows {
            self.next_seq = self.next_seq.max(r.seq + 1);
            let g = self
                .groups
                .entry(r.group.clone())
                .or_insert_with(|| Group::new(1, None, now));
            if !r.running {
                g.waiting.push(r.id.clone());
            }
            let seq = r.seq;
            let entry = NewEntry {
                id: r.id,
                group: r.group,
                command: r.command,
                cwd: r.cwd,
                cli_pid: r.cli_pid,
                running: r.running,
                child_pid: r.child_pid,
                enqueued_ms: r.enqueued_ms,
                started_ms: r.started_ms,
            };
            let entry = Entry::new(entry, seq, NO_CONNECTION, None, Some(now + reclaim));
            self.entries.insert(entry.id.clone(), entry);
        }
    }

    pub fn setting(&self, key: &str) -> u64 {
        self.settings[key]
    }

    pub fn log(&self, msg: &str) {
        log(self.headless, msg);
    }

    pub fn next_conn(&mut self) -> u64 {
        self.next_conn += 1;
        self.next_conn
    }

    fn ensure_group(&mut self, name: &str, now: u64) {
        if !self.groups.contains_key(name) {
            self.groups
                .insert(name.to_string(), Group::new(1, None, now));
            self.persist_group(name);
            self.log(&format!("group {name} created (max 1)"));
        }
    }

    fn persist_group(&self, name: &str) {
        let g = &self.groups[name];
        let row = GroupRow {
            name: name.to_string(),
            max: g.max,
            max_runtime_ms: g.max_runtime_ms,
            last_used_ms: g.last_used_ms,
            pinned: g.pinned,
        };
        db_ok(self.headless, self.db.upsert_group(&row));
    }

    fn persist_entry(&self, id: &str) {
        db_ok(self.headless, self.db.upsert_entry(&self.entries[id].row()));
    }

    fn insert_entry(&mut self, conn: u64, owner: Tx, e: NewEntry) -> Result<(), String> {
        if !valid_group(&e.group) {
            return Err(bad_group(&e.group));
        }
        let now = now_ms();
        self.ensure_group(&e.group, now);
        let g = self
            .groups
            .get_mut(&e.group)
            .ok_or_else(|| bad_group(&e.group))?;
        g.last_used_ms = now;
        if !e.running {
            g.waiting.push(e.id.clone());
        }
        self.persist_group(&e.group);
        self.next_seq += 1;
        let id = e.id.clone();
        self.entries.insert(
            id.clone(),
            Entry::new(e, self.next_seq, conn, Some(owner), None),
        );
        self.persist_entry(&id);
        Ok(())
    }

    pub fn enqueue(&mut self, conn: u64, owner: Tx, e: NewEntry) -> Result<(), String> {
        if self.entries.contains_key(&e.id) {
            return Err(format!("entry {} already exists", e.id));
        }
        let queued = format!(
            "{}: queued {} `{}` (pid {})",
            e.group,
            e.id,
            one_line(&e.command),
            e.cli_pid
        );
        self.insert_entry(conn, owner, e)?;
        self.log(&queued);
        self.schedule();
        Ok(())
    }

    pub fn reattach(&mut self, conn: u64, owner: Tx, e: NewEntry) -> Result<(), String> {
        let id = e.id.clone();
        let running = e.running;
        if let Some(existing) = self.entries.get_mut(&id) {
            if existing.owner.as_ref().is_some_and(|t| !t.is_closed()) {
                return Err(format!("entry {id} is held by a live connection"));
            }
            existing.owner = Some(owner);
            existing.conn = conn;
            existing.cli_pid = e.cli_pid;
            existing.reclaim_deadline = None;
            existing.last_position_sent = None;
            existing.child_pid = e.child_pid.or(existing.child_pid);
            if running && !existing.running {
                existing.running = true;
                existing.started_ms = e.started_ms.or_else(|| Some(now_ms()));
                if let Some(g) = self.groups.get_mut(&existing.group) {
                    g.waiting.retain(|w| w != &id);
                }
            }
            self.persist_entry(&id);
        } else {
            self.insert_entry(conn, owner, e)?;
        }
        let state = if running { "running" } else { "waiting" };
        self.log(&format!("{id} reattached ({state})"));
        self.schedule();
        Ok(())
    }

    pub fn started(&mut self, id: &str, child_pid: u32) {
        if let Some(e) = self.entries.get_mut(id) {
            e.child_pid = Some(child_pid);
            self.persist_entry(id);
        }
    }

    pub fn exited(&mut self, id: &str, code: i32, cpu_ms: Option<u64>) {
        let Some(e) = self.entries.get_mut(id) else {
            return;
        };
        e.cpu_ms = cpu_ms;
        let outcome = match e.kicked {
            Some(KickReason::Kicked) => "kicked",
            Some(KickReason::RuntimeTimeout) => "runtime_timeout",
            None if code == 0 => "ok",
            None => "failed",
        };
        self.finish(id, outcome, Some(code));
    }

    pub fn disconnect(&mut self, conn: u64, id: &str) {
        let Some(e) = self.entries.get(id) else {
            return;
        };
        if e.conn != conn {
            return;
        }
        let outcome = match (e.kicked, e.running) {
            (Some(KickReason::Kicked), _) => "kicked",
            (Some(KickReason::RuntimeTimeout), _) => "runtime_timeout",
            (None, true) => "lost",
            (None, false) => "cancelled",
        };
        self.finish(id, outcome, None);
    }

    pub fn finish(&mut self, id: &str, outcome: &str, code: Option<i32>) {
        let Some(e) = self.entries.remove(id) else {
            return;
        };
        let now = now_ms();
        if let Some(g) = self.groups.get_mut(&e.group) {
            g.waiting.retain(|w| w != id);
            g.last_used_ms = now;
        }
        let key = job_key(&e.group, &e.cwd, &e.command);
        let conc = e
            .started_ms
            .and_then(|start| self.run_concurrency(&e, start, now));
        let row = HistoryRow {
            id,
            group: &e.group,
            command: &e.command,
            cwd: &e.cwd,
            enqueued_ms: e.enqueued_ms,
            started_ms: e.started_ms,
            ended_ms: now,
            exit_code: code,
            outcome,
            avg_cpu: e.avg_cpu(),
            max_rss: (e.samples > 0).then_some(e.max_rss),
            job_key: &key,
            limit_at_start: e.limit_at_start,
            conc,
            cpu_ms: e.cpu_ms,
            sys_mem_peak: e.sys_mem_peak,
            stalls: self.stalls_since(e.start_pressure),
            mem_level_max: e.mem_level_max,
        };
        db_ok(self.headless, self.db.insert_history(&row));
        db_ok(self.headless, self.db.delete_entry(id));
        self.advisor.on_finish(&e.group);
        let exit = code.map(|c| format!(" (exit {c})")).unwrap_or_default();
        self.log(&format!("{}: {id} {outcome}{exit}", e.group));
        self.schedule();
    }

    /// Concurrency the finished run `e` saw, from history plus the live queue.
    fn run_concurrency(&self, e: &Entry, start: u64, end: u64) -> Option<Concurrency> {
        let past = db_ok(self.headless, self.db.spans_overlapping(start, end))?;
        let live = self.entries.values().map(|o| Span {
            group: &o.group,
            enq: o.enqueued_ms,
            start: o.started_ms.filter(|_| o.running),
            end,
        });
        let me = Span {
            group: &e.group,
            enq: e.enqueued_ms,
            start: Some(start),
            end,
        };
        concurrency(
            &e.group,
            start,
            end,
            past.iter().map(|s| s.span()).chain(live).chain([me]),
        )
    }

    fn stalls_since(&self, start: Option<(u64, Pressure)>) -> Option<Stalls> {
        let (t0, p0) = start?;
        let last = self.sys.back()?;
        Some(last.pressure.since(&p0, last.ts.saturating_sub(t0)))
    }

    pub fn schedule(&mut self) {
        let now = now_ms();
        let headless = self.headless;
        let Self {
            groups,
            entries,
            db,
            sys,
            ..
        } = self;
        let start_pressure = sys.back().map(|s| (s.ts, s.pressure));
        for (name, g) in groups.iter_mut() {
            let mut running = entries
                .values()
                .filter(|e| e.running && &e.group == name)
                .count();
            let mut i = 0;
            while running < g.max as usize && i < g.waiting.len() {
                let Some(e) = entries.get_mut(&g.waiting[i]) else {
                    g.waiting.remove(i);
                    continue;
                };
                let Some(owner) = &e.owner else {
                    i += 1;
                    continue;
                };
                e.running = true;
                e.started_ms = Some(now);
                e.last_position_sent = None;
                e.limit_at_start = Some(g.max);
                e.start_pressure = start_pressure;
                let _ = owner.send(Resp::Granted {
                    waited_ms: now.saturating_sub(e.enqueued_ms),
                });
                db_ok(headless, db.upsert_entry(&e.row()));
                log(headless, &format!("{name}: started {}", e.id));
                g.waiting.remove(i);
                g.last_used_ms = now;
                running += 1;
            }
            if g.waiting.is_empty() {
                continue;
            }
            let started: Vec<u64> = entries
                .values()
                .filter(|e| e.running && &e.group == name)
                .filter_map(|e| e.started_ms)
                .collect();
            let etas = eta_list(g.hist.p50_run_ms, g.max, &started, g.waiting.len(), now);
            for (idx, (id, eta_ms)) in g.waiting.iter().zip(etas).enumerate() {
                let Some(e) = entries.get_mut(id) else {
                    continue;
                };
                let sent = (idx + 1, g.max, running);
                if e.last_position_sent == Some(sent) {
                    continue;
                }
                let Some(owner) = &e.owner else { continue };
                let _ = owner.send(Resp::Position {
                    id: id.clone(),
                    group: name.clone(),
                    position: idx + 1,
                    running,
                    max: g.max,
                    eta_ms,
                });
                e.last_position_sent = Some(sent);
            }
        }
    }

    pub fn wait_timeout(&mut self, id: &str) {
        self.finish(id, "wait_timeout", None);
    }

    fn kick_with(&mut self, id: &str, reason: KickReason) {
        let grace = self.setting("server.kick_grace");
        let outcome = match reason {
            KickReason::Kicked => "kicked",
            KickReason::RuntimeTimeout => "runtime_timeout",
        };
        let Some(e) = self.entries.get_mut(id) else {
            return;
        };
        match (&e.owner, e.running) {
            (Some(owner), true) => {
                let _ = owner.send(Resp::Kick {
                    reason,
                    grace_ms: grace,
                });
                e.kicked = Some(reason);
            }
            (Some(owner), false) => {
                let _ = owner.send(Resp::Kick {
                    reason,
                    grace_ms: grace,
                });
                self.finish(id, outcome, None);
            }
            (None, true) => {
                if let Some(pid) = e.child_pid {
                    signal_process_group(pid, libc::SIGTERM);
                    self.pending_sigkills.push((pid, now_ms() + grace));
                }
                self.finish(id, outcome, None);
            }
            (None, false) => self.finish(id, outcome, None),
        }
    }

    pub fn kick(&mut self, actor: &str, id: &str) -> Result<String, String> {
        let e = self
            .entries
            .get(id)
            .ok_or_else(|| format!("no entry {id}"))?;
        let key = format!("kick {}/{id}", e.group);
        let command = e.command.clone();
        self.kick_with(id, KickReason::Kicked);
        self.record_audit(actor, &key, &command, "kicked");
        Ok(format!("kicked {id}"))
    }

    pub fn move_entry(&mut self, actor: &str, id: &str, to: usize) -> Result<String, String> {
        let e = self
            .entries
            .get(id)
            .ok_or_else(|| format!("no entry {id}"))?;
        if e.running {
            return Err(format!("entry {id} is already running"));
        }
        let group = e.group.clone();
        let g = self
            .groups
            .get_mut(&group)
            .ok_or_else(|| format!("no group {group}"))?;
        let from = g
            .waiting
            .iter()
            .position(|w| w == id)
            .ok_or_else(|| format!("entry {id} is not queued"))?;
        let to = to.clamp(1, g.waiting.len());
        let moved = g.waiting.remove(from);
        g.waiting.insert(to - 1, moved);
        let order = g.waiting.clone();
        let mut seqs: Vec<i64> = order
            .iter()
            .filter_map(|w| self.entries.get(w).map(|e| e.seq))
            .collect();
        seqs.sort_unstable();
        for (w, seq) in order.iter().zip(seqs) {
            if let Some(e) = self.entries.get_mut(w) {
                e.seq = seq;
            }
            db_ok(self.headless, self.db.set_entry_seq(w, seq));
        }
        self.record_audit(
            actor,
            &format!("move {group}/{id}"),
            &(from + 1).to_string(),
            &to.to_string(),
        );
        self.schedule();
        Ok(format!("moved {id} to position {to}"))
    }

    pub fn config_items(&self) -> Vec<ConfigItem> {
        let server = SETTINGS.iter().map(|(k, _)| ConfigItem {
            key: (*k).to_string(),
            value: fmt_duration(self.setting(k)),
        });
        let groups = self.groups.iter().flat_map(|(name, g)| {
            [
                ConfigItem {
                    key: format!("group.{name}.max"),
                    value: g.max.to_string(),
                },
                ConfigItem {
                    key: format!("group.{name}.max_runtime"),
                    value: fmt_runtime(g.max_runtime_ms),
                },
                ConfigItem {
                    key: format!("group.{name}.pinned"),
                    value: g.pinned.to_string(),
                },
            ]
        });
        server.chain(groups).collect()
    }

    pub fn config_get(&self, key: &str) -> Result<String, String> {
        self.config_items()
            .into_iter()
            .find(|i| i.key == key)
            .map(|i| i.value)
            .ok_or_else(|| unknown_key(key))
    }

    pub fn config_set(
        &mut self,
        actor: &str,
        key: &str,
        value: &str,
    ) -> Result<(String, String), String> {
        let value = value.trim();
        let (old, new) = if let Some(rest) = key.strip_prefix("group.") {
            let (name, field) = rest.rsplit_once('.').ok_or_else(|| unknown_key(key))?;
            let change = match field {
                "max" => GroupChange::Max(value.parse().map_err(|_| {
                    format!("`{value}` is not a whole number ≥ 0 (0 pauses the group)")
                })?),
                "max_runtime" => GroupChange::Runtime(match value {
                    "none" | "0" => None,
                    v => Some(parse_duration(v)?),
                }),
                "pinned" => GroupChange::Pinned(
                    value
                        .parse()
                        .map_err(|_| format!("`{value}` is not `true` or `false`"))?,
                ),
                _ => return Err(unknown_key(key)),
            };
            self.change_group(name, change)?
        } else if let Some(slot) = self.settings.get_mut(key) {
            let ms = parse_duration(value)?;
            if ms == 0 {
                return Err(format!("{key} must be greater than zero"));
            }
            let old = fmt_duration(*slot);
            *slot = ms;
            let new = fmt_duration(ms);
            db_ok(self.headless, self.db.set_setting(key, &new));
            (old, new)
        } else {
            return Err(unknown_key(key));
        };
        self.record_audit(actor, key, &old, &new);
        self.schedule();
        Ok((old, new))
    }

    fn change_group(
        &mut self,
        name: &str,
        change: GroupChange,
    ) -> Result<(String, String), String> {
        if !valid_group(name) {
            return Err(bad_group(name));
        }
        self.ensure_group(name, now_ms());
        let g = self.groups.get_mut(name).ok_or_else(|| bad_group(name))?;
        let (old, new) = match change {
            GroupChange::Max(max) => (
                std::mem::replace(&mut g.max, max).to_string(),
                max.to_string(),
            ),
            GroupChange::Runtime(rt) => (
                fmt_runtime(std::mem::replace(&mut g.max_runtime_ms, rt)),
                fmt_runtime(rt),
            ),
            GroupChange::Pinned(pinned) => (
                std::mem::replace(&mut g.pinned, pinned).to_string(),
                pinned.to_string(),
            ),
        };
        self.persist_group(name);
        let dropped = match change {
            GroupChange::Pinned(true) => self.advisor.forget(name),
            GroupChange::Max(max) => self.advisor.limit_changed(name, max),
            _ => None,
        };
        self.save_advisor(now_ms(), dropped.as_slice());
        Ok((old, new))
    }

    fn record_audit(&mut self, actor: &str, key: &str, old: &str, new: &str) {
        let row = AuditEntry {
            ts_ms: now_ms(),
            actor: actor.to_string(),
            key: key.to_string(),
            old: old.to_string(),
            new: new.to_string(),
        };
        db_ok(self.headless, self.db.insert_audit(&row));
        let change = format!("{key}: {old} → {new}");
        self.log(&format!("{change} ({actor})"));
        self.toast = Some((change, row.ts_ms));
        self.audit.push_front(row);
        self.audit.truncate(AUDIT_KEEP);
    }

    /// Starts shutting the server down. Queue entries stay in the database, so their CLIs
    /// pick up where they were if a server is back within `cli.retry_window`.
    pub fn shutdown(&mut self, actor: &str) -> String {
        let running = self.entries.values().filter(|e| e.running).count();
        let waiting = self.entries.len() - running;
        self.record_audit(actor, "server", "running", "shut down");
        self.stop.send_replace(actor.to_string());
        let mut message = vec![format!("server stopped (pid {})", std::process::id())];
        if running > 0 {
            message.push(format!("running commands keep going ({running})"));
        }
        if waiting > 0 {
            let window = fmt_duration(self.setting("cli.retry_window"));
            message.push(format!(
                "waiting ones ({waiting}) give up unless a server is back within {window}"
            ));
        }
        message.join("; ")
    }

    pub fn accept_suggestion(
        &mut self,
        actor: &str,
        id: u64,
    ) -> Result<(String, String, String), String> {
        let accepted = self.advisor.accept(id)?;
        let key = format!("group.{}.max", accepted.group);
        let to = accepted.proposal.to.to_string();
        self.save_advisor(now_ms(), &[accepted]);
        let (old, new) = self.config_set(actor, &key, &to)?;
        Ok((key, old, new))
    }

    pub fn dismiss_suggestion(&mut self, id: u64, now: u64) -> Result<String, String> {
        let (dismissed, away) = self.advisor.dismiss(id, now)?;
        self.save_advisor(now, &[dismissed]);
        Ok(format!(
            "dismissed suggestion #{id} for {}, unless its evidence doubles or the limit changes",
            fmt_duration(away)
        ))
    }

    pub fn suggestions(&self) -> Vec<Suggestion> {
        self.advisor
            .pending()
            .into_iter()
            .map(|p| Suggestion {
                id: p.id,
                group: p.group.to_string(),
                kind: p.proposal.kind.as_str().to_string(),
                from: p.proposal.from,
                to: p.proposal.to,
                reason: p.proposal.why(),
                created_ms: p.created_ms,
            })
            .collect()
    }

    pub fn tick(&mut self, now: u64) {
        let unreclaimed: Vec<String> = self
            .entries
            .values()
            .filter(|e| e.reclaim_deadline.is_some_and(|d| d <= now))
            .map(|e| e.id.clone())
            .collect();
        for id in unreclaimed {
            self.finish(&id, "lost", None);
        }
        let over_runtime: Vec<String> = self
            .entries
            .values()
            .filter(|e| e.running && e.kicked.is_none())
            .filter(|e| {
                let limit = self.groups.get(&e.group).and_then(|g| g.max_runtime_ms);
                matches!((limit, e.started_ms), (Some(l), Some(s)) if now.saturating_sub(s) > l)
            })
            .map(|e| e.id.clone())
            .collect();
        for id in over_runtime {
            self.log(&format!("{id} exceeded its group's max runtime"));
            self.kick_with(&id, KickReason::RuntimeTimeout);
        }
        self.pending_sigkills.retain(|&(pid, at)| {
            if at <= now {
                signal_process_group(pid, libc::SIGKILL);
            }
            at > now
        });
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_sub(*at) > TOAST_MS)
        {
            self.toast = None;
        }
    }

    pub fn refresh_hist(&mut self, now: u64) {
        let since = now.saturating_sub(self.setting("server.retention"));
        for (name, g) in &mut self.groups {
            if let Some(h) = db_ok(self.headless, self.db.hist_stats(name, since)) {
                g.hist = h;
            }
        }
    }

    pub fn prune(&mut self, now: u64) {
        let cutoff = now.saturating_sub(self.setting("server.retention"));
        db_ok(self.headless, self.db.prune(cutoff));
        let idle: Vec<String> = self
            .groups
            .iter()
            .filter(|(name, g)| {
                g.last_used_ms < cutoff && !self.entries.values().any(|e| &e.group == *name)
            })
            .map(|(n, _)| n.clone())
            .collect();
        for name in idle {
            self.groups.remove(&name);
            let dropped = self.advisor.forget(&name);
            self.save_advisor(now, dropped.as_slice());
            db_ok(self.headless, self.db.delete_group(&name));
            self.log(&format!("group {name} pruned (idle)"));
        }
        self.audit.retain(|a| a.ts_ms >= cutoff);
    }

    pub fn record_sample(
        &mut self,
        s: SysSample,
        cpu_rss_by_entry: &HashMap<String, (f64, u64)>,
        ncpu: usize,
        total_mem: u64,
    ) {
        self.ncpu = ncpu.max(1);
        self.total_mem = total_mem;
        for e in self.entries.values_mut() {
            if e.running {
                e.sys_mem_peak = e.sys_mem_peak.max(Some(s.mem_used));
                e.mem_level_max = e.mem_level_max.max(s.pressure.mem_level);
            }
            if let Some(&(cpu, rss)) = cpu_rss_by_entry.get(&e.id) {
                e.cpu = Some(cpu);
                e.rss = Some(rss);
                e.cpu_sum += cpu;
                e.samples += 1;
                e.max_rss = e.max_rss.max(rss);
            } else {
                e.cpu = None;
                e.rss = None;
            }
        }
        let now = s.ts;
        self.sys.push_back(s);
        while self
            .sys
            .front()
            .is_some_and(|f| now.saturating_sub(f.ts) > WINDOW_MS)
        {
            self.sys.pop_front();
        }
    }

    /// Runs the advisor: the live safety path every call, and the run-history rules for
    /// groups that are due. Only suggests; limits change when the user accepts.
    pub fn advisor_tick(&mut self, now: u64) {
        if self.total_mem == 0 {
            return;
        }
        let live: Vec<LiveGroup> = self
            .groups
            .iter()
            .filter(|(_, g)| !g.pinned)
            .map(|(name, g)| {
                let running = self
                    .entries
                    .values()
                    .filter(|e| e.running && &e.group == name);
                LiveGroup {
                    name,
                    max: g.max,
                    running: running.clone().count(),
                    running_rss: running.filter_map(|e| e.rss).sum(),
                }
            })
            .collect();
        let mut events = self.advisor.live(self.live_pressure(now), &live, now);
        drop(live);
        let due: Vec<(&String, u32)> = self
            .groups
            .iter()
            .filter(|(name, g)| !g.pinned && self.advisor.due(name, now))
            .map(|(name, g)| (name, g.max))
            .collect();
        let evaluated = !due.is_empty();
        if evaluated {
            let since = now.saturating_sub(advisor::LOOKBACK_MS);
            let runs = db_ok(self.headless, self.db.advisor_runs(since)).unwrap_or_default();
            let changes = db_ok(self.headless, self.db.max_changes(since)).unwrap_or_default();
            let mut by_group: HashMap<&str, Vec<&Run>> = HashMap::new();
            for r in &runs {
                by_group.entry(&r.group).or_default().push(r);
            }
            let inputs: Vec<GroupInput> = due
                .into_iter()
                .map(|(name, max)| GroupInput {
                    name,
                    max,
                    runs: by_group.remove(name.as_str()).unwrap_or_default(),
                    changes: changes.get(name).map_or(&[], Vec::as_slice),
                })
                .collect();
            events.extend(self.advisor.evaluate(&inputs, self.total_mem, now));
        }
        if evaluated || !events.is_empty() {
            self.save_advisor(now, &events);
        }
    }

    /// Logs what happened to suggestions and saves the advisor's state.
    fn save_advisor(&self, now: u64, events: &[advisor::Event]) {
        for e in events {
            let summary = e.proposal.summary(&e.group);
            self.log(&format!("suggestion {}: {summary}", e.transition));
            db_ok(
                self.headless,
                self.db.insert_suggestion_event(now, e, &summary),
            );
        }
        match serde_json::to_string(&self.advisor) {
            Ok(state) => drop(db_ok(self.headless, self.db.save_advisor_state(&state))),
            Err(e) => self.log(&format!("cannot save suggestions: {e}")),
        }
    }

    fn live_pressure(&self, now: u64) -> LivePressure {
        let Some(last) = self.sys.back() else {
            return LivePressure::default();
        };
        let window = || {
            self.sys
                .iter()
                .filter(|s| now.saturating_sub(s.ts) <= advisor::LIVE_WINDOW_MS)
        };
        let first = window().next().unwrap_or(last);
        let used = window().map(|s| s.mem_used).max().unwrap_or(0);
        LivePressure {
            ram_used: percent(used, self.total_mem) / 100.0,
            mem_full_pct: last
                .pressure
                .since(&first.pressure, last.ts.saturating_sub(first.ts))
                .mem_full,
            mem_level: last.pressure.mem_level,
        }
    }

    pub fn suggestion_log(&self, limit: usize) -> Result<Vec<SuggestionEvent>, String> {
        self.db.suggestion_log(limit).map_err(|e| e.to_string())
    }

    pub fn dashboard(&self) -> Dashboard {
        Dashboard {
            groups: self.status(None),
            load: self
                .sys
                .iter()
                .map(|s| LoadSample {
                    ts_ms: s.ts,
                    cpu: s.cpu,
                    mem: s.mem,
                })
                .collect(),
            swap: self.sys.back().map(|s| s.swap),
            ncpu: self.ncpu,
            total_mem: self.total_mem,
            suggestions: self.suggestions(),
            audit: self.audit.iter().take(DASHBOARD_AUDIT).cloned().collect(),
            toast: self.toast.as_ref().map(|(m, _)| m.clone()),
            settings: SETTINGS
                .iter()
                .map(|(k, _)| ConfigItem {
                    key: (*k).to_string(),
                    value: fmt_duration(self.setting(k)),
                })
                .collect(),
        }
    }

    pub fn status(&self, only: Option<&str>) -> Vec<GroupStatus> {
        let now = now_ms();
        self.groups
            .iter()
            .filter(|(name, _)| only.is_none_or(|o| o == name.as_str()))
            .map(|(name, g)| self.group_status(name, g, now))
            .collect()
    }

    fn group_status(&self, name: &str, g: &Group, now: u64) -> GroupStatus {
        let mut entries: Vec<EntryStatus> = self
            .entries
            .values()
            .filter(|e| e.group == name)
            .map(|e| EntryStatus {
                id: e.id.clone(),
                running: e.running,
                position: g.waiting.iter().position(|w| w == &e.id).map(|p| p + 1),
                cli_pid: e.cli_pid,
                child_pid: e.child_pid,
                cwd: e.cwd.clone(),
                command: e.command.clone(),
                waited_ms: e.started_ms.unwrap_or(now).saturating_sub(e.enqueued_ms),
                run_ms: e.started_ms.map(|s| now.saturating_sub(s)),
                disconnected: e.owner.is_none(),
                cpu: e.cpu,
                rss: e.rss,
            })
            .collect();
        entries.sort_by_key(|e| (e.position.unwrap_or(0), Reverse(e.run_ms)));
        let running: Vec<&EntryStatus> = entries.iter().filter(|e| e.running).collect();
        let live_cpu: Vec<f64> = running.iter().filter_map(|e| e.cpu).collect();
        let live_rss: Vec<u64> = running.iter().filter_map(|e| e.rss).collect();
        GroupStatus {
            name: name.to_string(),
            max: g.max,
            max_runtime_ms: g.max_runtime_ms,
            pinned: g.pinned,
            running: running.len(),
            waiting: g.waiting.len(),
            longest_wait_ms: entries
                .iter()
                .filter(|e| !e.running)
                .map(|e| e.waited_ms)
                .max(),
            longest_run_ms: running.iter().filter_map(|e| e.run_ms).max(),
            avg_cpu: g.hist.avg_cpu.or_else(|| average(&live_cpu)),
            avg_rss: g.hist.avg_rss.or_else(|| average_u64(&live_rss)),
            timeouts: g.hist.timeouts,
            p50_wait_ms: g.hist.p50_wait_ms,
            p95_wait_ms: g.hist.p95_wait_ms,
            p50_run_ms: g.hist.p50_run_ms,
            p95_run_ms: g.hist.p95_run_ms,
            entries,
        }
    }
}

fn fmt_runtime(ms: Option<u64>) -> String {
    ms.map_or_else(|| "none".to_string(), fmt_duration)
}

#[cfg(test)]
mod tests {
    use super::{State, eta_list};
    use crate::{
        server::{
            db::{Db, GroupRow, HistoryRow},
            runstats::Concurrency,
        },
        util::now_ms,
    };

    const HOUR: u64 = 3_600_000;

    /// A server with one group at max 1 whose 20 runs, each queued for ten minutes, all
    /// ended about `age_ms` ago: worth a trial increase if the runs still count.
    fn state_with_queued_runs(dir: &tempfile::TempDir, age_ms: u64) -> State {
        const MIN: u64 = 60_000;
        const GIB: u64 = 1 << 30;
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = now_ms();
        db.upsert_group(&GroupRow {
            name: "g".into(),
            max: 1,
            max_runtime_ms: None,
            last_used_ms: now,
            pinned: false,
        })
        .unwrap();
        for i in 0..20 {
            let end = now - age_ms - i * MIN;
            db.insert_history(&HistoryRow {
                id: &i.to_string(),
                group: "g",
                command: "make",
                cwd: "/repo",
                enqueued_ms: end - 11 * MIN,
                started_ms: Some(end - MIN),
                ended_ms: end,
                exit_code: Some(0),
                outcome: "ok",
                avg_cpu: None,
                max_rss: Some(2 * GIB),
                job_key: "k",
                limit_at_start: Some(1),
                conc: Some(Concurrency {
                    grp: 1.0,
                    all: 1.0,
                    grp_waiting: 1.0,
                }),
                cpu_ms: None,
                sys_mem_peak: Some(12 * GIB),
                stalls: None,
                mem_level_max: None,
            })
            .unwrap();
        }
        let mut st = State::load(db, false);
        st.total_mem = 47 * GIB;
        st
    }

    /// Suggestion log, oldest first, as `event kind`.
    fn logged(st: &State) -> Vec<String> {
        let log = st.suggestion_log(10).unwrap();
        log.into_iter()
            .rev()
            .map(|e| format!("{} {}", e.event, e.kind))
            .collect()
    }

    fn tick_hours(st: &mut State, hours: std::ops::RangeInclusive<u64>) {
        let now = now_ms();
        for hour in hours {
            st.advisor_tick(now + hour * HOUR);
        }
    }

    #[test]
    fn pinned_groups_get_no_suggestions_and_drop_the_pending_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = state_with_queued_runs(&dir, HOUR);
        st.config_set("test", "group.g.pinned", "true").unwrap();
        tick_hours(&mut st, 0..=4);
        assert_eq!(logged(&st), [""; 0]);

        st.config_set("test", "group.g.pinned", "false").unwrap();
        tick_hours(&mut st, 5..=7);
        assert_eq!(logged(&st), ["suggest trial"]);

        st.config_set("test", "group.g.pinned", "true").unwrap();
        tick_hours(&mut st, 8..=12);
        // Pinning logs at the real time, before the simulated ticks.
        assert_eq!(logged(&st), ["obsolete trial", "suggest trial"]);
    }

    fn reopened(dir: &tempfile::TempDir) -> State {
        let mut st = State::load(Db::open(&dir.path().join("state.db")).unwrap(), false);
        st.total_mem = 47 << 30;
        st
    }

    #[test]
    fn suggestions_survive_a_restart_and_can_be_accepted_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = state_with_queued_runs(&dir, HOUR);
        tick_hours(&mut st, 0..=2);
        let before = st.suggestions();
        assert_eq!(before.len(), 1);
        assert_eq!((before[0].from, before[0].to), (1, 2));
        drop(st);

        let mut st = reopened(&dir);
        assert_eq!(st.suggestions()[0].id, before[0].id);
        assert_eq!(
            st.config_get("group.g.max").unwrap(),
            "1",
            "only a suggestion"
        );
        st.accept_suggestion("test", before[0].id).unwrap();
        assert_eq!(st.config_get("group.g.max").unwrap(), "2");
        assert!(st.suggestions().is_empty());
        assert!(st.accept_suggestion("test", before[0].id).is_err());
        drop(st);
        assert!(reopened(&dir).suggestions().is_empty());
    }

    #[test]
    fn dismissed_suggestions_stay_dismissed_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = state_with_queued_runs(&dir, HOUR);
        tick_hours(&mut st, 0..=2);
        let id = st.suggestions()[0].id;
        let reply = st.dismiss_suggestion(id, now_ms() + 2 * HOUR).unwrap();
        assert!(reply.contains("for 1d"), "{reply}");
        drop(st);
        let mut st = reopened(&dir);
        tick_hours(&mut st, 3..=20);
        assert!(st.suggestions().is_empty());
        assert_eq!(st.config_get("group.g.max").unwrap(), "1");
    }

    #[test]
    fn changing_the_limit_yourself_clears_the_suggestion_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = state_with_queued_runs(&dir, HOUR);
        tick_hours(&mut st, 0..=2);
        st.config_set("test", "group.g.max", "1").unwrap();
        assert_eq!(st.suggestions().len(), 1, "same value, same advice");
        st.config_set("test", "group.g.max", "3").unwrap();
        assert!(st.suggestions().is_empty());
    }

    #[test]
    fn pin_survives_a_restart_and_rejects_other_values() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = state_with_queued_runs(&dir, HOUR);
        assert_eq!(st.config_get("group.g.pinned").unwrap(), "false");
        st.config_set("test", "group.g.pinned", "true").unwrap();
        assert!(st.config_set("test", "group.g.pinned", "maybe").is_err());
        drop(st);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let st = State::load(db, false);
        assert_eq!(st.config_get("group.g.pinned").unwrap(), "true");
        assert_eq!(st.config_get("group.g.max").unwrap(), "1");
    }

    #[test]
    fn advisor_only_looks_back_seven_days() {
        for (age, expected) in [
            (6 * 24 * HOUR, &["suggest trial"][..]),
            (7 * 24 * HOUR + 60_000, &[]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut st = state_with_queued_runs(&dir, age);
            tick_hours(&mut st, 0..=2);
            assert_eq!(logged(&st), expected);
        }
    }

    #[test]
    fn eta_uses_idle_slot_then_running_finish_then_next_cycle() {
        let etas = eta_list(Some(30_000), 2, &[90_000], 3, 100_000);
        assert_eq!(etas, vec![Some(0), Some(20_000), Some(30_000)]);
    }

    #[test]
    fn eta_unknown_without_history_or_when_paused() {
        assert_eq!(eta_list(None, 2, &[], 2, 0), vec![None, None]);
        assert_eq!(eta_list(Some(1), 0, &[], 1, 0), vec![None]);
    }

    #[test]
    fn eta_when_overcommitted_skips_first_finisher() {
        let etas = eta_list(Some(10_000), 2, &[95_000, 92_000, 91_000], 1, 100_000);
        assert_eq!(etas, vec![Some(2_000)]);
    }
}
