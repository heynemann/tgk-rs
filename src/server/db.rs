use std::{collections::HashMap, path::Path};

use rusqlite::{Connection, OptionalExtension, params};

use super::{
    pressure::Stalls,
    runstats::{Concurrency, Span, concurrency, job_key},
};
use crate::proto::AuditEntry;

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS groups (
    name TEXT PRIMARY KEY,
    max INTEGER NOT NULL,
    max_runtime_ms INTEGER,
    last_used_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS entries (
    id TEXT PRIMARY KEY,
    grp TEXT NOT NULL,
    seq INTEGER NOT NULL,
    command TEXT NOT NULL,
    cwd TEXT NOT NULL,
    cli_pid INTEGER NOT NULL,
    child_pid INTEGER,
    running INTEGER NOT NULL,
    enqueued_ms INTEGER NOT NULL,
    started_ms INTEGER
);
CREATE TABLE IF NOT EXISTS history (
    id TEXT NOT NULL,
    grp TEXT NOT NULL,
    command TEXT NOT NULL,
    cwd TEXT NOT NULL,
    enqueued_ms INTEGER NOT NULL,
    started_ms INTEGER,
    ended_ms INTEGER NOT NULL,
    exit_code INTEGER,
    outcome TEXT NOT NULL,
    avg_cpu REAL,
    max_rss INTEGER
);
CREATE INDEX IF NOT EXISTS history_grp_ended ON history (grp, ended_ms);
CREATE INDEX IF NOT EXISTS history_ended ON history (ended_ms);
CREATE TABLE IF NOT EXISTS audit (
    ts_ms INTEGER NOT NULL,
    actor TEXT NOT NULL,
    key TEXT NOT NULL,
    old TEXT NOT NULL,
    new TEXT NOT NULL
);
";

/// Per-run columns added after the first release; `migrate` adds any that are missing.
const HISTORY_COLUMNS: [(&str, &str); 13] = [
    ("job_key", "TEXT"),
    ("limit_at_start", "INTEGER"),
    ("grp_conc", "REAL"),
    ("all_conc", "REAL"),
    ("grp_waiting", "REAL"),
    ("cpu_ms", "INTEGER"),
    ("sys_mem_peak", "INTEGER"),
    ("psi_cpu_some", "REAL"),
    ("psi_mem_some", "REAL"),
    ("psi_mem_full", "REAL"),
    ("psi_io_full", "REAL"),
    ("oom_kills", "INTEGER"),
    ("mem_level_max", "INTEGER"),
];

pub struct Db(Connection);

pub struct GroupRow {
    pub name: String,
    pub max: u32,
    pub max_runtime_ms: Option<u64>,
    pub last_used_ms: u64,
}

pub struct EntryRow {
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
}

pub struct HistoryRow<'a> {
    pub id: &'a str,
    pub group: &'a str,
    pub command: &'a str,
    pub cwd: &'a str,
    pub enqueued_ms: u64,
    pub started_ms: Option<u64>,
    pub ended_ms: u64,
    pub exit_code: Option<i32>,
    pub outcome: &'a str,
    pub avg_cpu: Option<f64>,
    pub max_rss: Option<u64>,
    pub job_key: &'a str,
    pub limit_at_start: Option<u32>,
    pub conc: Option<Concurrency>,
    pub cpu_ms: Option<u64>,
    pub sys_mem_peak: Option<u64>,
    pub stalls: Option<Stalls>,
    pub mem_level_max: Option<u8>,
}

pub struct SpanRow {
    pub group: String,
    pub enq: u64,
    pub start: Option<u64>,
    pub end: u64,
}

impl SpanRow {
    pub fn span(&self) -> Span<'_> {
        Span {
            group: &self.group,
            enq: self.enq,
            start: self.start,
            end: self.end,
        }
    }
}

/// Audited `(ts, old, new)` changes of each group's `max`, oldest first.
struct LimitHistory {
    changes: HashMap<String, Vec<(u64, String, String)>>,
    current: HashMap<String, u32>,
}

impl LimitHistory {
    /// The group's `max` at `t`: the last change before it, else the value the first
    /// later change replaced, else today's value.
    fn at(&self, group: &str, t: u64) -> Option<u32> {
        let Some(changes) = self.changes.get(group) else {
            return self.current.get(group).copied();
        };
        let i = changes.partition_point(|c| c.0 <= t);
        let value = match i {
            0 => &changes.first()?.1,
            _ => &changes[i - 1].2,
        };
        value.parse().ok()
    }
}

#[derive(Default, Clone)]
pub struct HistStats {
    pub p50_wait_ms: Option<u64>,
    pub p95_wait_ms: Option<u64>,
    pub p50_run_ms: Option<u64>,
    pub p95_run_ms: Option<u64>,
    pub timeouts: u64,
    pub avg_cpu: Option<f64>,
    pub avg_rss: Option<u64>,
}

fn percentile(sorted: &[u64], p: usize) -> Option<u64> {
    (!sorted.is_empty()).then(|| sorted[(sorted.len() - 1) * p / 100])
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let c = Connection::open(path)?;
        c.execute_batch(SCHEMA)?;
        let db = Db(c);
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        let have: Vec<String> = self
            .0
            .prepare("SELECT name FROM pragma_table_info('history')")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for (name, ty) in HISTORY_COLUMNS {
            if !have.iter().any(|h| h == name) {
                self.0
                    .execute_batch(&format!("ALTER TABLE history ADD COLUMN {name} {ty}"))?;
            }
        }
        Ok(())
    }

    /// Fills `job_key`, `limit_at_start` and the concurrency columns for rows written
    /// before they existed. Rows without a `job_key` mark the work left; returns how many
    /// rows it updated.
    pub fn backfill(&self) -> rusqlite::Result<usize> {
        struct Row {
            rowid: i64,
            span: SpanRow,
            command: String,
            cwd: String,
            pending: bool,
        }
        let rows: Vec<Row> = self
            .0
            .prepare(
                "SELECT rowid, grp, enqueued_ms, started_ms, ended_ms, command, cwd,
                        job_key IS NULL
                 FROM history ORDER BY enqueued_ms",
            )?
            .query_map([], |r| {
                Ok(Row {
                    rowid: r.get(0)?,
                    span: SpanRow {
                        group: r.get(1)?,
                        enq: r.get(2)?,
                        start: r.get(3)?,
                        end: r.get(4)?,
                    },
                    command: r.get(5)?,
                    cwd: r.get(6)?,
                    pending: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        if !rows.iter().any(|r| r.pending) {
            return Ok(0);
        }
        let limits = self.limit_history()?;
        let longest = rows
            .iter()
            .map(|r| r.span.end.saturating_sub(r.span.enq))
            .max()
            .unwrap_or(0);
        let tx = self.0.unchecked_transaction()?;
        let mut update = tx.prepare(
            "UPDATE history SET job_key = ?2, limit_at_start = ?3,
                    grp_conc = ?4, all_conc = ?5, grp_waiting = ?6
             WHERE rowid = ?1",
        )?;
        let mut updated = 0;
        for r in rows.iter().filter(|r| r.pending) {
            let s = &r.span;
            let conc = s.start.and_then(|start| {
                // A span overlapping [start, end) began after start - longest.
                let from = rows.partition_point(|o| o.span.enq < start.saturating_sub(longest));
                let to = rows.partition_point(|o| o.span.enq < s.end);
                concurrency(
                    &s.group,
                    start,
                    s.end,
                    rows[from..to].iter().map(|o| o.span.span()),
                )
            });
            let limit = s.start.and_then(|t| limits.at(&s.group, t));
            update.execute(params![
                r.rowid,
                job_key(&s.group, &r.cwd, &r.command),
                limit,
                conc.map(|c| c.grp),
                conc.map(|c| c.all),
                conc.map(|c| c.grp_waiting),
            ])?;
            updated += 1;
        }
        drop(update);
        tx.commit()?;
        Ok(updated)
    }

    /// Each group's `max` over time, from the audit log plus the current value.
    fn limit_history(&self) -> rusqlite::Result<LimitHistory> {
        let mut changes: HashMap<String, Vec<(u64, String, String)>> = HashMap::new();
        let mut st = self
            .0
            .prepare("SELECT ts_ms, key, old, new FROM audit ORDER BY ts_ms")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let key: String = r.get(1)?;
            let Some(group) = key
                .strip_prefix("group.")
                .and_then(|k| k.strip_suffix(".max"))
            else {
                continue;
            };
            changes
                .entry(group.to_string())
                .or_default()
                .push((r.get(0)?, r.get(2)?, r.get(3)?));
        }
        let current = self
            .groups()?
            .into_iter()
            .map(|g| (g.name, g.max))
            .collect();
        Ok(LimitHistory { changes, current })
    }

    /// Runs overlapping `[from, to)` while queued or running.
    pub fn spans_overlapping(&self, from: u64, to: u64) -> rusqlite::Result<Vec<SpanRow>> {
        let mut st = self.0.prepare_cached(
            "SELECT grp, enqueued_ms, started_ms, ended_ms FROM history
             WHERE ended_ms > ?1 AND enqueued_ms < ?2",
        )?;
        st.query_map(params![from, to], |r| {
            Ok(SpanRow {
                group: r.get(0)?,
                enq: r.get(1)?,
                start: r.get(2)?,
                end: r.get(3)?,
            })
        })?
        .collect()
    }

    pub fn settings(&self) -> rusqlite::Result<Vec<(String, String)>> {
        let mut st = self.0.prepare("SELECT key, value FROM settings")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.0
            .execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = ?2",
                params![key, value],
            )
            .map(drop)
    }

    pub fn groups(&self) -> rusqlite::Result<Vec<GroupRow>> {
        let mut st = self
            .0
            .prepare("SELECT name, max, max_runtime_ms, last_used_ms FROM groups")?;
        st.query_map([], |r| {
            Ok(GroupRow {
                name: r.get(0)?,
                max: r.get(1)?,
                max_runtime_ms: r.get(2)?,
                last_used_ms: r.get(3)?,
            })
        })?
        .collect()
    }

    pub fn upsert_group(&self, g: &GroupRow) -> rusqlite::Result<()> {
        self.0
            .execute(
                "INSERT INTO groups (name, max, max_runtime_ms, last_used_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (name) DO UPDATE
                 SET max = ?2, max_runtime_ms = ?3, last_used_ms = ?4",
                params![g.name, g.max, g.max_runtime_ms, g.last_used_ms],
            )
            .map(drop)
    }

    pub fn delete_group(&self, name: &str) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM groups WHERE name = ?1", [name])
            .map(drop)
    }

    pub fn entries(&self) -> rusqlite::Result<Vec<EntryRow>> {
        let mut st = self.0.prepare(
            "SELECT id, grp, seq, command, cwd, cli_pid, child_pid, running, enqueued_ms, started_ms
             FROM entries ORDER BY seq",
        )?;
        st.query_map([], |r| {
            Ok(EntryRow {
                id: r.get(0)?,
                group: r.get(1)?,
                seq: r.get(2)?,
                command: r.get(3)?,
                cwd: r.get(4)?,
                cli_pid: r.get(5)?,
                child_pid: r.get(6)?,
                running: r.get(7)?,
                enqueued_ms: r.get(8)?,
                started_ms: r.get(9)?,
            })
        })?
        .collect()
    }

    pub fn upsert_entry(&self, e: &EntryRow) -> rusqlite::Result<()> {
        self.0
            .execute(
                "INSERT OR REPLACE INTO entries
                 (id, grp, seq, command, cwd, cli_pid, child_pid, running, enqueued_ms, started_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    e.id,
                    e.group,
                    e.seq,
                    e.command,
                    e.cwd,
                    e.cli_pid,
                    e.child_pid,
                    e.running,
                    e.enqueued_ms,
                    e.started_ms
                ],
            )
            .map(drop)
    }

    pub fn set_entry_seq(&self, id: &str, seq: i64) -> rusqlite::Result<()> {
        self.0
            .execute(
                "UPDATE entries SET seq = ?2 WHERE id = ?1",
                params![id, seq],
            )
            .map(drop)
    }

    pub fn delete_entry(&self, id: &str) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM entries WHERE id = ?1", [id])
            .map(drop)
    }

    pub fn insert_history(&self, h: &HistoryRow) -> rusqlite::Result<()> {
        self.0
            .execute(
                "INSERT INTO history
                 (id, grp, command, cwd, enqueued_ms, started_ms, ended_ms,
                  exit_code, outcome, avg_cpu, max_rss,
                  job_key, limit_at_start, grp_conc, all_conc, grp_waiting, cpu_ms,
                  sys_mem_peak, psi_cpu_some, psi_mem_some, psi_mem_full, psi_io_full,
                  oom_kills, mem_level_max)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                         ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
                params![
                    h.id,
                    h.group,
                    h.command,
                    h.cwd,
                    h.enqueued_ms,
                    h.started_ms,
                    h.ended_ms,
                    h.exit_code,
                    h.outcome,
                    h.avg_cpu,
                    h.max_rss,
                    h.job_key,
                    h.limit_at_start,
                    h.conc.map(|c| c.grp),
                    h.conc.map(|c| c.all),
                    h.conc.map(|c| c.grp_waiting),
                    h.cpu_ms,
                    h.sys_mem_peak,
                    h.stalls.and_then(|s| s.cpu_some),
                    h.stalls.and_then(|s| s.mem_some),
                    h.stalls.and_then(|s| s.mem_full),
                    h.stalls.and_then(|s| s.io_full),
                    h.stalls.and_then(|s| s.oom_kills),
                    h.mem_level_max
                ],
            )
            .map(drop)
    }

    pub fn hist_stats(&self, group: &str, since_ms: u64) -> rusqlite::Result<HistStats> {
        let mut waits = Vec::new();
        let mut completed_runs = Vec::new();
        let mut timeouts = 0;
        let mut st = self.0.prepare_cached(
            "SELECT enqueued_ms, started_ms, ended_ms, outcome FROM history
             WHERE grp = ?1 AND ended_ms >= ?2",
        )?;
        let mut rows = st.query(params![group, since_ms])?;
        while let Some(r) = rows.next()? {
            let enqueued: u64 = r.get(0)?;
            let started: Option<u64> = r.get(1)?;
            let ended: u64 = r.get(2)?;
            let outcome: String = r.get(3)?;
            if outcome.ends_with("timeout") {
                timeouts += 1;
            }
            let Some(started) = started else { continue };
            waits.push(started.saturating_sub(enqueued));
            if matches!(outcome.as_str(), "ok" | "failed") {
                completed_runs.push(ended.saturating_sub(started));
            }
        }
        waits.sort_unstable();
        completed_runs.sort_unstable();
        let (avg_cpu, avg_rss) = self
            .0
            .prepare_cached(
                "SELECT AVG(avg_cpu), CAST(AVG(max_rss) AS INTEGER) FROM history
                 WHERE grp = ?1 AND ended_ms >= ?2",
            )?
            .query_row(params![group, since_ms], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .unwrap_or((None, None));
        Ok(HistStats {
            p50_wait_ms: percentile(&waits, 50),
            p95_wait_ms: percentile(&waits, 95),
            p50_run_ms: percentile(&completed_runs, 50),
            p95_run_ms: percentile(&completed_runs, 95),
            timeouts,
            avg_cpu,
            avg_rss,
        })
    }

    pub fn insert_audit(&self, a: &AuditEntry) -> rusqlite::Result<()> {
        self.0
            .execute(
                "INSERT INTO audit (ts_ms, actor, key, old, new) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![a.ts_ms, a.actor, a.key, a.old, a.new],
            )
            .map(drop)
    }

    pub fn recent_audit(&self, limit: usize) -> rusqlite::Result<Vec<AuditEntry>> {
        let mut st = self.0.prepare(
            "SELECT ts_ms, actor, key, old, new FROM audit ORDER BY ts_ms DESC LIMIT ?1",
        )?;
        st.query_map([limit], |r| {
            Ok(AuditEntry {
                ts_ms: r.get(0)?,
                actor: r.get(1)?,
                key: r.get(2)?,
                old: r.get(3)?,
                new: r.get(4)?,
            })
        })?
        .collect()
    }

    pub fn prune(&self, before_ms: u64) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM history WHERE ended_ms < ?1", [before_ms])?;
        self.0
            .execute("DELETE FROM audit WHERE ts_ms < ?1", [before_ms])
            .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::LimitHistory;

    #[test]
    fn limit_at_start_reads_audit_around_the_run() {
        let change = |ts, old: &str, new: &str| (ts, old.to_string(), new.to_string());
        let h = LimitHistory {
            changes: HashMap::from([(
                "g".to_string(),
                vec![change(100, "1", "3"), change(200, "3", "2")],
            )]),
            current: HashMap::from([("g".to_string(), 2), ("quiet".to_string(), 4)]),
        };
        assert_eq!(
            h.at("g", 50),
            Some(1),
            "before any change: the first old value"
        );
        assert_eq!(
            h.at("g", 100),
            Some(3),
            "a change at the start time applies"
        );
        assert_eq!(h.at("g", 150), Some(3));
        assert_eq!(h.at("g", 900), Some(2));
        assert_eq!(h.at("quiet", 5), Some(4), "never changed: today's value");
        assert_eq!(h.at("gone", 5), None);
    }
}
