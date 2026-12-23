//! Shadow-mode concurrency advisor (docs/suggestions-research.md §5.3–§5.4).
//!
//! Decides from finished runs over days instead of a short utilization window, and only
//! reports what it would suggest; no live suggestions are made until the cut-over.

use std::collections::{HashMap, VecDeque};

use serde::Serialize;

use crate::util::count_f64;

const MIN_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MIN_MS;
const DAY_MS: u64 = 24 * HOUR_MS;
pub const LOOKBACK_MS: u64 = 7 * DAY_MS;

const EVAL_EVERY_RUNS: usize = 5;
const EVAL_EVERY_MS: u64 = HOUR_MS;
const SUSTAIN_MS: u64 = 2 * HOUR_MS;
const SUSTAIN_EVALS: u32 = 3;
const EXPIRE_MS: u64 = 2 * HOUR_MS;
const SETTLE_RUNS: usize = 10;
const SETTLE_CAP_MS: u64 = 7 * DAY_MS;
const BACKOFF_MS: [u64; 3] = [DAY_MS, 3 * DAY_MS, 7 * DAY_MS];
const DAILY_CAP: usize = 3;
const SAFETY_GAP_MS: u64 = DAY_MS;

const MIN_WAIT_MIN_PER_DAY: f64 = 10.0;
const MIN_BINDING: f64 = 0.20;
const MEM_BUDGET: f64 = 0.85;
const OOM_BUMP: f64 = 1.2;
/// Share of RAM in use above which an OOM kill counts as the machine running out.
const OOM_SYS_MEM: f64 = 0.90;
const MIN_PEAKS: usize = 5;
const MIN_AT_LIMIT: usize = 10;
/// Quantiles kept of each side of a memory projection, which adds up every pair.
const MIX_POINTS: usize = 200;
const MIN_BAND: usize = 5;
const MIN_JOB_RUNS: usize = 3;
const MAX_FIT_POINTS: usize = 300;
const GAIN_BAR: f64 = 0.10;
const CROWDED: f64 = 1.5;
const PSI_MEM_FULL_BAR: f64 = 10.0;
const MAC_WARNING: u8 = 2;
const Z90: f64 = 1.645;
/// Strict because the test reruns with every few finished runs: 7 of 7 flips, 10 of 11.
const FLIP_ALPHA: f64 = 0.01;

const FLAP_PENALTY: f64 = 1000.0;
const FLAP_SUPPRESS: f64 = 2000.0;
const FLAP_REUSE: f64 = 750.0;
const FLAP_HALF_LIFE_MS: f64 = 3_600_000.0;
const FLAP_WINDOW_MS: u64 = DAY_MS;

pub const LIVE_WINDOW_MS: u64 = 30_000;
const LIVE_STRIKES: u32 = 2;

/// One finished run inside the lookback window.
#[derive(Clone, Debug, Default)]
pub struct Run {
    pub group: String,
    pub job_key: Option<String>,
    pub outcome: String,
    pub enq: u64,
    pub start: Option<u64>,
    pub end: u64,
    pub limit: Option<u32>,
    pub grp_conc: Option<f64>,
    pub all_conc: Option<f64>,
    pub grp_waiting: Option<f64>,
    pub max_rss: Option<u64>,
    pub sys_mem_peak: Option<u64>,
    pub psi_mem_full: Option<f64>,
    pub mem_level_max: Option<u8>,
    pub oom_kills: Option<u64>,
}

impl Run {
    fn run_ms(&self) -> Option<u64> {
        Some(self.end.saturating_sub(self.start?))
    }

    fn crowded(&self) -> bool {
        self.grp_conc.is_some_and(|c| c >= CROWDED)
    }

    /// The machine ran out of memory during the run. The kernel's counter also counts
    /// kills by a cgroup's own memory limit (containers, `systemd-run` scopes), which say
    /// nothing about concurrency, so memory must have been nearly full too.
    fn oom(&self, total_mem: u64) -> bool {
        self.oom_kills.is_some_and(|k| k > 0)
            && self
                .sys_mem_peak
                .is_some_and(|m| as_f64(m) >= as_f64(total_mem) * OOM_SYS_MEM)
    }

    fn pressured(&self) -> bool {
        self.psi_mem_full.is_some_and(|p| p >= PSI_MEM_FULL_BAR)
            || self.mem_level_max.is_some_and(|l| l >= MAC_WARNING)
    }

    /// Hard memory evidence against running this many at once.
    fn memory_incident(&self, total_mem: u64) -> bool {
        self.crowded() && (self.oom(total_mem) || self.pressured())
    }
}

/// An audited change of a group's `max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxChange {
    pub ts: u64,
    pub old: Option<u32>,
    pub new: Option<u32>,
}

pub struct GroupInput<'a> {
    pub name: &'a str,
    pub max: u32,
    /// Finished runs of this group in the lookback, any order.
    pub runs: Vec<&'a Run>,
    /// Changes of this group's `max`, oldest first.
    pub changes: &'a [MaxChange],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Increase,
    Trial,
    Decrease,
    Note,
}

impl Kind {
    fn up(self) -> bool {
        matches!(self, Kind::Increase | Kind::Trial | Kind::Note)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Increase => "increase",
            Kind::Trial => "trial",
            Kind::Decrease => "decrease",
            Kind::Note => "note",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Evidence {
    pub runs: usize,
    pub runs_at_limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_min_per_day: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_peak_bytes: Option<u64>,
    /// What one run in a hundred would reach.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_worst_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_bytes: Option<u64>,
    /// Theil–Sen slope of job-normalized log run time per extra same-group run, with
    /// its 90% interval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slope: Option<[f64; 3]>,
    /// Throughput gain of one more slot, 90% interval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gain: Option<[f64; 2]>,
    /// Back-to-back runs of one job that failed `[only at max, only with fewer]` at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_flips: Option<[usize; 2]>,
    pub incidents: usize,
    pub oom_incidents: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_mem_full: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<usize>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Proposal {
    pub kind: Kind,
    pub from: u32,
    pub to: u32,
    pub rule: &'static str,
    pub urgent: bool,
    pub evidence: Evidence,
}

impl Proposal {
    /// How strong the case is, for "re-suggest only once the evidence doubles".
    fn strength(&self) -> f64 {
        let e = &self.evidence;
        match self.kind {
            Kind::Decrease => e.slope.map_or(count_f64(e.incidents), |s| s[1]),
            _ => e.wait_min_per_day.unwrap_or(0.0),
        }
    }

    /// Ranks competing routine proposals: queueing relieved per byte of memory added.
    fn score(&self) -> f64 {
        let req = self.evidence.req_bytes.map_or(1.0, |b| as_f64(b.max(1)));
        self.strength() / req
    }

    pub fn summary(&self, group: &str) -> String {
        let e = &self.evidence;
        let arrow = match self.kind {
            Kind::Increase | Kind::Trial => "↑",
            Kind::Decrease => "↓",
            Kind::Note => "·",
        };
        let change = if self.from == self.to {
            format!("max {}", self.from)
        } else {
            format!("max {} → {}", self.from, self.to)
        };
        let mut why = vec![self.rule.to_string()];
        if let Some(w) = e.wait_min_per_day {
            let bind = e
                .binding_share
                .map(|b| {
                    format!(
                        ", at limit with runs waiting {:.0}% of busy time",
                        b * 100.0
                    )
                })
                .unwrap_or_default();
            why.push(format!("queues {w:.0} min/day{bind}"));
        }
        if let (Some(p), Some(w), Some(b)) = (
            e.projected_peak_bytes,
            e.projected_worst_bytes,
            e.budget_bytes,
        ) {
            why.push(format!(
                "one more run projects {} ({} for 1 run in 100) of {} budget",
                gib(p),
                gib(w),
                gib(b)
            ));
        }
        if let Some([lo, hi]) = e.gain {
            why.push(format!(
                "throughput {:+.0}%…{:+.0}%",
                lo * 100.0,
                hi * 100.0
            ));
        }
        if let (Kind::Decrease, Some([at_max, fewer])) = (self.kind, e.failure_flips) {
            why.push(format!(
                "of back-to-back runs of one command, {at_max} failed only at the limit and \
                 {fewer} only with fewer"
            ));
        }
        if e.incidents > 0 {
            why.push(format!(
                "{} crowded runs under memory pressure ({} OOM)",
                e.incidents, e.oom_incidents
            ));
        }
        if let Some(p) = e.live_mem_full {
            why.push(format!("memory stalled {p:.0}% of the last 30 s"));
        }
        format!(
            "{arrow} {group} {change} ({}): {}",
            self.kind.as_str(),
            why.join("; ")
        )
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", as_f64(bytes) / f64::from(1u32 << 30))
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Hold(&'static str),
    Propose(Box<Proposal>),
}

#[expect(
    clippy::cast_precision_loss,
    reason = "byte counts and durations stay far below 2^52"
)]
fn as_f64(x: u64) -> f64 {
    x as f64
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "callers pass finite non-negative byte counts below 2^64"
)]
fn as_u64(x: f64) -> u64 {
    x as u64
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "callers pass rounded indexes into a slice they hold"
)]
fn as_index(x: f64) -> usize {
    x.max(0.0) as usize
}

/// Up to `MIX_POINTS` evenly spaced quantiles of an unsorted sample.
fn thin(mut values: Vec<f64>) -> Vec<f64> {
    if values.len() <= MIX_POINTS {
        return values;
    }
    values.sort_by(f64::total_cmp);
    let last = values.len() - 1;
    (0..MIX_POINTS)
        .map(|i| values[i * last / (MIX_POINTS - 1)])
        .collect()
}

/// Nearest-rank percentile of an unsorted sample.
fn percentile(values: &mut [f64], p: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let idx = ((count_f64(values.len()) - 1.0) * p).round();
    values.get(as_index(idx)).copied()
}

/// Flips between back-to-back runs of one job where both the outcome and the crowding
/// changed: how many failed only at `m` runs at once, and how many only with fewer.
///
/// Most failures are broken code, whatever else is running, so failure rates mislead: one
/// broken test rerun while runs overlapped looks like contention. If crowding doesn't
/// matter, these flips go either way equally often, and reruns with the same result don't
/// count at all. Each run is in at most one flip, so flips are independent.
fn failure_flips(runs: &[&Run], m: u32) -> [usize; 2] {
    let mut by_job: HashMap<&str, Vec<(u64, bool, bool)>> = HashMap::new();
    for r in runs {
        let failed = match r.outcome.as_str() {
            "ok" => false,
            "failed" | "runtime_timeout" | "lost" => true,
            _ => continue,
        };
        let (Some(key), Some(c)) = (r.job_key.as_deref(), r.grp_conc) else {
            continue;
        };
        let at_max = in_band(c, m);
        if at_max || c < f64::from(m) - 0.5 {
            by_job.entry(key).or_default().push((r.end, failed, at_max));
        }
    }
    let mut flips = [0, 0];
    for job in by_job.values_mut() {
        job.sort_by_key(|r| r.0);
        let mut i = 1;
        while i < job.len() {
            let ((_, failed, at_max), (_, next_failed, next_at_max)) = (job[i - 1], job[i]);
            if failed != next_failed && at_max != next_at_max {
                flips[usize::from(failed != at_max)] += 1;
                i += 1;
            }
            i += 1;
        }
    }
    flips
}

/// One-sided sign test: chance of at least `hits` out of `hits + misses` fair coin flips.
fn sign_test([hits, misses]: [usize; 2]) -> f64 {
    let n = hits + misses;
    let mut term = 0.5f64.powf(count_f64(n));
    let mut tail = 0.0;
    for k in 0..=misses {
        tail += term;
        term *= count_f64(n - k) / count_f64(k + 1);
    }
    tail
}

/// Theil–Sen slope with Sen's 90% interval.
fn theil_sen(points: &[(f64, f64)]) -> Option<[f64; 3]> {
    let mut slopes = Vec::new();
    for (i, a) in points.iter().enumerate() {
        for b in &points[i + 1..] {
            let dx = b.0 - a.0;
            if dx.abs() > 1e-9 {
                slopes.push((b.1 - a.1) / dx);
            }
        }
    }
    if slopes.len() < 3 {
        return None;
    }
    slopes.sort_by(f64::total_cmp);
    let n = count_f64(points.len());
    let total = count_f64(slopes.len());
    let c = Z90 * (n * (n - 1.0) * (2.0 * n + 5.0) / 18.0).sqrt();
    let last = slopes.len() - 1;
    let at = |x: f64| slopes[as_index(x).min(last)];
    Some([
        slopes[slopes.len() / 2],
        at(((total - c) / 2.0).floor()),
        at(total.midpoint(c).ceil()),
    ])
}

/// `(x, job-normalized ln run time)` for clean runs whose job ran at least
/// `MIN_JOB_RUNS` times; the most recent `MAX_FIT_POINTS`.
fn fit_points(runs: &[&Run], x: impl Fn(&Run) -> Option<f64>) -> Vec<(f64, f64)> {
    let mut clean: Vec<&Run> = runs
        .iter()
        .copied()
        .filter(|r| r.outcome == "ok" && r.job_key.is_some() && r.run_ms().is_some_and(|ms| ms > 0))
        .collect();
    clean.sort_by_key(|r| std::cmp::Reverse(r.end));
    clean.truncate(MAX_FIT_POINTS);
    let mut by_job: HashMap<&str, Vec<f64>> = HashMap::new();
    for r in &clean {
        let (Some(key), Some(ms)) = (r.job_key.as_deref(), r.run_ms()) else {
            continue;
        };
        by_job.entry(key).or_default().push(as_f64(ms).ln());
    }
    let medians: HashMap<&str, f64> = by_job
        .into_iter()
        .filter(|(_, v)| v.len() >= MIN_JOB_RUNS)
        .filter_map(|(k, mut v)| Some((k, percentile(&mut v, 0.5)?)))
        .collect();
    clean
        .iter()
        .filter_map(|r| {
            let base = medians.get(r.job_key.as_deref()?)?;
            Some((x(r)?, as_f64(r.run_ms()?).ln() - base))
        })
        .collect()
}

fn in_band(c: f64, k: u32) -> bool {
    let k = f64::from(k);
    c >= k - 0.5 && c < k + 0.5
}

/// Decides one group from its run history. Pure: same input, same verdict.
#[expect(
    clippy::too_many_lines,
    reason = "one ordered rule list reads best in one place"
)]
pub fn evaluate_group(g: &GroupInput, total_mem: u64, now: u64) -> Verdict {
    let m = g.max;
    if m == 0 {
        return Verdict::Hold("paused");
    }
    let at_m: Vec<&Run> = g
        .runs
        .iter()
        .copied()
        .filter(|r| r.limit == Some(m) && r.start.is_some())
        .collect();
    let mut ev = Evidence {
        runs: g.runs.len(),
        runs_at_limit: at_m.len(),
        ..Evidence::default()
    };
    let propose = |kind, to, rule, urgent, evidence| {
        Verdict::Propose(Box::new(Proposal {
            kind,
            from: m,
            to,
            rule,
            urgent,
            evidence,
        }))
    };

    // Safety path: hard memory evidence at the current limit, settled or not.
    ev.oom_incidents = at_m
        .iter()
        .filter(|r| r.crowded() && r.oom(total_mem))
        .count();
    ev.incidents = at_m.iter().filter(|r| r.memory_incident(total_mem)).count();
    if m >= 2 && (ev.oom_incidents >= 1 || ev.incidents >= 2) {
        return propose(
            Kind::Decrease,
            m - 1,
            "memory pressure while runs overlapped",
            true,
            ev,
        );
    }

    if let Some(last) = g.changes.last() {
        let since = g
            .runs
            .iter()
            .filter(|r| r.start.is_some_and(|s| s >= last.ts))
            .count();
        if since < SETTLE_RUNS && now.saturating_sub(last.ts) < SETTLE_CAP_MS {
            return Verdict::Hold("settling after a change");
        }
    }

    let flips = failure_flips(&g.runs, m);
    ev.failure_flips = (flips != [0, 0]).then_some(flips);

    // Throughput: slowdown per extra same-group run.
    let points = fit_points(&g.runs, |r| r.grp_conc);
    let banded = |k| points.iter().filter(|p| in_band(p.0, k)).count() >= MIN_BAND;
    let fit = theil_sen(&points);
    ev.slope = fit;
    let comparable = m >= 2 && banded(m - 1) && banded(m);
    if let (Some([_, lo, hi]), true) = (fit, comparable || (banded(m) && banded(m + 1))) {
        let ratio = f64::from(m + 1) / f64::from(m);
        ev.gain = Some([ratio * (-hi).exp() - 1.0, ratio * (-lo).exp() - 1.0]);
    }

    if m >= 2 && sign_test(flips) <= FLIP_ALPHA {
        return propose(
            Kind::Decrease,
            m - 1,
            "failures rise with concurrency",
            false,
            ev,
        );
    }
    if let (Some([_, lo, hi]), true) = (fit, comparable)
        && lo >= (f64::from(m) / f64::from(m - 1)).ln()
    {
        let other = theil_sen(&fit_points(&g.runs, |r| Some(r.all_conc? - r.grp_conc?)));
        if other.is_some_and(|o| o[1] > hi) {
            return propose(
                Kind::Note,
                m,
                "slowed by other groups' load, not this group's",
                false,
                ev,
            );
        }
        return propose(
            Kind::Decrease,
            m - 1,
            "an extra run slows the others more than it adds",
            false,
            ev,
        );
    }

    // Increase: real demand at the current limit.
    let earliest = at_m.iter().map(|r| r.enq).min().unwrap_or(now);
    let days = (as_f64(now.saturating_sub(earliest)) / as_f64(DAY_MS)).clamp(1.0, 7.0);
    let waited: u64 = at_m
        .iter()
        .filter_map(|r| Some(r.start?.saturating_sub(r.enq)))
        .sum();
    let wait_per_day = as_f64(waited) / as_f64(MIN_MS) / days;
    let (mut busy, mut bound) = (0.0, 0.0);
    for r in &at_m {
        if let (Some(ms), Some(w)) = (r.run_ms(), r.grp_waiting) {
            busy += as_f64(ms);
            bound += as_f64(ms) * w.min(1.0);
        }
    }
    ev.wait_min_per_day = Some(wait_per_day);
    ev.binding_share = (busy > 0.0).then(|| bound / busy);
    if wait_per_day < MIN_WAIT_MIN_PER_DAY || ev.binding_share.is_none_or(|b| b < MIN_BINDING) {
        return Verdict::Hold("limit does not bind");
    }
    if g.runs.iter().any(|r| r.memory_incident(total_mem)) {
        return Verdict::Hold("memory pressure seen in the lookback");
    }

    // Memory envelope: every measured system peak at the limit, plus every run's own
    // peak. Adding up the actual mix rather than two high percentiles matters when a few
    // runs are far bigger than the rest: those rarely meet.
    let bump = if g.runs.iter().any(|r| r.oom(total_mem)) {
        OOM_BUMP
    } else {
        1.0
    };
    let mut peaks: Vec<f64> = g
        .runs
        .iter()
        .filter_map(|r| r.max_rss)
        .map(|rss| as_f64(rss) * bump)
        .collect();
    if peaks.len() < MIN_PEAKS {
        return Verdict::Hold("too few runs to size memory");
    }
    ev.req_bytes = percentile(&mut peaks, 0.9).map(as_u64);
    let at_limit: Vec<f64> = at_m
        .iter()
        .filter(|r| r.grp_conc.is_some_and(|c| c >= f64::from(m) - 0.5))
        .filter_map(|r| r.sys_mem_peak)
        .map(as_f64)
        .collect();
    if at_limit.len() < MIN_AT_LIMIT {
        return Verdict::Hold("too few runs at the limit to size memory");
    }
    let peaks = thin(peaks);
    let mut sums: Vec<f64> = thin(at_limit)
        .iter()
        .flat_map(|sys| peaks.iter().map(move |run| sys + run))
        .collect();
    let projected = percentile(&mut sums, 0.9).unwrap_or(0.0);
    let budget = as_f64(total_mem) * MEM_BUDGET;
    ev.projected_peak_bytes = Some(as_u64(projected));
    ev.projected_worst_bytes = percentile(&mut sums, 0.99).map(as_u64);
    ev.budget_bytes = Some(as_u64(budget));
    if projected > budget {
        return propose(
            Kind::Note,
            m,
            "queues, but one more run would not fit in memory",
            false,
            ev,
        );
    }

    match ev.gain {
        Some([lo, _]) if lo >= GAIN_BAR => propose(
            Kind::Increase,
            m + 1,
            "runs queue and one more fits",
            false,
            ev,
        ),
        Some([_, hi]) if hi < GAIN_BAR => Verdict::Hold("one more run would not add throughput"),
        _ => propose(
            Kind::Trial,
            m + 1,
            "runs queue and one more fits; throughput unmeasured",
            false,
            ev,
        ),
    }
}

/// RFC 2439-style damping over audited `max` changes: each reversal within a day adds a
/// penalty that halves every hour; suppressed from `FLAP_SUPPRESS` until `FLAP_REUSE`.
pub fn flap_suppressed(changes: &[MaxChange], now: u64) -> bool {
    let decay = |p: f64, dt: u64| p * 0.5f64.powf(as_f64(dt) / FLAP_HALF_LIFE_MS);
    let (mut penalty, mut at, mut suppressed) = (0.0, 0, false);
    let mut prev: Option<(u64, bool)> = None;
    for c in changes {
        let (Some(old), Some(new)) = (c.old, c.new) else {
            continue;
        };
        if old == new {
            continue;
        }
        let up = new > old;
        penalty = decay(penalty, c.ts.saturating_sub(at));
        at = c.ts;
        if suppressed && penalty <= FLAP_REUSE {
            suppressed = false;
        }
        if prev.is_some_and(|(t, was_up)| was_up != up && c.ts.saturating_sub(t) <= FLAP_WINDOW_MS)
        {
            penalty += FLAP_PENALTY;
            suppressed |= penalty >= FLAP_SUPPRESS;
        }
        prev = Some((c.ts, up));
    }
    suppressed && decay(penalty, now.saturating_sub(at)) > FLAP_REUSE
}

/// What the shadow advisor reports.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub group: String,
    /// `suggest`, `expire` (evidence gone for `EXPIRE_MS`) or `obsolete` (max changed or
    /// group pinned).
    pub transition: &'static str,
    pub proposal: Proposal,
}

#[derive(Default)]
struct Track {
    last_eval_ms: u64,
    finished_since_eval: usize,
    candidate: Option<(Kind, u32, u64, u32)>,
    active: Option<Active>,
    /// Indexed by `Kind::up`: `[down, up]`.
    backoff: [Backoff; 2],
    last_safety_ms: Option<u64>,
}

impl Track {
    /// Drops the active suggestion once its evidence has been gone for `EXPIRE_MS`,
    /// backing off its direction like a dismissal.
    fn expire(&mut self, max: u32, now: u64) -> Option<Proposal> {
        if self
            .active
            .as_ref()
            .is_none_or(|a| now.saturating_sub(a.last_true_ms) < EXPIRE_MS)
        {
            return None;
        }
        let a = self.active.take()?;
        let slot = &mut self.backoff[usize::from(a.proposal.kind.up())];
        *slot = Backoff {
            until_ms: now + BACKOFF_MS[slot.level.min(BACKOFF_MS.len() - 1)],
            level: slot.level + 1,
            strength: a.proposal.strength(),
            max,
        };
        Some(a.proposal)
    }
}

struct Active {
    proposal: Proposal,
    last_true_ms: u64,
}

#[derive(Default, Clone, Copy)]
struct Backoff {
    until_ms: u64,
    level: usize,
    strength: f64,
    max: u32,
}

/// Lifecycle state for shadow suggestions: sustained evidence, one per group, expiry,
/// backoff after expiry, flap damping, a daily cap and one routine change machine-wide.
#[derive(Default)]
pub struct Shadow {
    groups: HashMap<String, Track>,
    emitted: VecDeque<u64>,
    strikes: u32,
}

/// Memory pressure over the last `LIVE_WINDOW_MS` of 2 s samples.
#[derive(Clone, Copy, Debug, Default)]
pub struct LivePressure {
    /// Linux PSI `memory full`, percent of the window.
    pub mem_full_pct: Option<f64>,
    /// macOS memory-pressure level at the latest sample.
    pub mem_level: Option<u8>,
}

impl LivePressure {
    fn stalled(self) -> bool {
        self.mem_full_pct.is_some_and(|p| p >= PSI_MEM_FULL_BAR)
            || self.mem_level.is_some_and(|l| l >= MAC_WARNING)
    }
}

/// Live state of one group for the 2 s safety path.
pub struct LiveGroup<'a> {
    pub name: &'a str,
    pub max: u32,
    pub running: usize,
    pub running_rss: u64,
}

impl Shadow {
    pub fn on_finish(&mut self, group: &str) {
        self.groups
            .entry(group.to_string())
            .or_default()
            .finished_since_eval += 1;
    }

    /// Drops everything about a group that was just pinned; reports its pending
    /// suggestion as obsolete.
    pub fn forget(&mut self, group: &str) -> Option<Event> {
        let active = self.groups.remove(group)?.active?;
        Some(event(group, "obsolete", active.proposal))
    }

    pub fn due(&self, group: &str, now: u64) -> bool {
        self.groups.get(group).is_none_or(|t| {
            t.finished_since_eval >= EVAL_EVERY_RUNS
                || now.saturating_sub(t.last_eval_ms) >= EVAL_EVERY_MS
        })
    }

    fn routine_active(&self) -> bool {
        self.groups.values().any(|t| {
            t.active
                .as_ref()
                .is_some_and(|a| !a.proposal.urgent && a.proposal.kind != Kind::Note)
        })
    }

    /// Evaluates the given (due) groups and returns what changed.
    pub fn evaluate(&mut self, groups: &[GroupInput], total_mem: u64, now: u64) -> Vec<Event> {
        let mut events = Vec::new();
        let mut ready: Vec<(String, Proposal)> = Vec::new();
        for g in groups {
            let proposal = match evaluate_group(g, total_mem, now) {
                Verdict::Propose(p) => Some(*p),
                Verdict::Hold(_) => None,
            };
            let t = self.groups.entry(g.name.to_string()).or_default();
            t.last_eval_ms = now;
            t.finished_since_eval = 0;
            if t.active.as_ref().is_some_and(|a| a.proposal.from != g.max) {
                let a = t.active.take().expect("checked above");
                t.backoff = [Backoff::default(); 2];
                events.push(event(g.name, "obsolete", a.proposal));
            }
            let mut fresh = None;
            match proposal {
                Some(p) if t.active.as_ref().is_some_and(|a| same(&a.proposal, &p)) => {
                    if let Some(a) = &mut t.active {
                        a.last_true_ms = now;
                    }
                    t.candidate = None;
                }
                Some(p) if p.urgent => {
                    t.candidate = None;
                    if t.last_safety_ms
                        .is_none_or(|s| now.saturating_sub(s) >= SAFETY_GAP_MS)
                    {
                        t.last_safety_ms = Some(now);
                        fresh = Some(p);
                    }
                }
                Some(p) => {
                    let c = match t.candidate {
                        Some((kind, to, first, evals)) if kind == p.kind && to == p.to => {
                            (kind, to, first, evals + 1)
                        }
                        _ => (p.kind, p.to, now, 1),
                    };
                    t.candidate = Some(c);
                    let sustained = c.3 >= SUSTAIN_EVALS && now.saturating_sub(c.2) >= SUSTAIN_MS;
                    let b = t.backoff[usize::from(p.kind.up())];
                    let backed_off =
                        now < b.until_ms && g.max == b.max && p.strength() < 2.0 * b.strength;
                    if sustained
                        && t.active.is_none()
                        && !backed_off
                        && !flap_suppressed(g.changes, now)
                    {
                        ready.push((g.name.to_string(), p));
                    }
                }
                None => t.candidate = None,
            }
            if let Some(p) = fresh {
                let replaced = t.active.replace(Active {
                    proposal: p.clone(),
                    last_true_ms: now,
                });
                if let Some(old) = replaced {
                    events.push(event(g.name, "obsolete", old.proposal));
                }
                events.push(event(g.name, "suggest", p));
            }
            if let Some(p) = t.expire(g.max, now) {
                events.push(event(g.name, "expire", p));
            }
        }
        ready.sort_by(|a, b| b.1.score().total_cmp(&a.1.score()));
        while self
            .emitted
            .front()
            .is_some_and(|t| now.saturating_sub(*t) >= DAY_MS)
        {
            self.emitted.pop_front();
        }
        for (name, p) in ready {
            let note = p.kind == Kind::Note;
            if !note && (self.routine_active() || self.emitted.len() >= DAILY_CAP) {
                continue;
            }
            if !note {
                self.emitted.push_back(now);
            }
            let t = self.groups.entry(name.clone()).or_default();
            t.candidate = None;
            t.active = Some(Active {
                proposal: p.clone(),
                last_true_ms: now,
            });
            events.push(event(&name, "suggest", p));
        }
        events
    }

    /// Safety path on the 2 s samples, called every 30 s: memory stalls in two
    /// consecutive checks put the group at its limit with the most resident memory
    /// down by one.
    pub fn live(&mut self, pressure: LivePressure, groups: &[LiveGroup], now: u64) -> Vec<Event> {
        let mut events = Vec::new();
        if pressure.stalled() {
            self.strikes += 1;
        } else {
            self.strikes = 0;
        }
        if self.strikes < LIVE_STRIKES {
            return events;
        }
        let target = groups
            .iter()
            .filter(|g| g.max >= 2 && g.running >= g.max as usize)
            .filter(|g| {
                self.groups.get(g.name).is_none_or(|t| {
                    t.last_safety_ms
                        .is_none_or(|s| now.saturating_sub(s) >= SAFETY_GAP_MS)
                })
            })
            .max_by_key(|g| g.running_rss);
        let Some(target) = target else {
            return events;
        };
        self.strikes = 0;
        let p = Proposal {
            kind: Kind::Decrease,
            from: target.max,
            to: target.max - 1,
            rule: "memory stalls right now",
            urgent: true,
            evidence: Evidence {
                live_mem_full: pressure.mem_full_pct,
                running: Some(target.running),
                ..Evidence::default()
            },
        };
        let t = self.groups.entry(target.name.to_string()).or_default();
        t.last_safety_ms = Some(now);
        t.candidate = None;
        let replaced = t.active.replace(Active {
            proposal: p.clone(),
            last_true_ms: now,
        });
        if let Some(old) = replaced {
            events.push(event(target.name, "obsolete", old.proposal));
        }
        events.push(event(target.name, "suggest", p));
        events
    }
}

fn same(a: &Proposal, b: &Proposal) -> bool {
    a.kind == b.kind && a.from == b.from && a.to == b.to
}

fn event(group: &str, transition: &'static str, proposal: Proposal) -> Event {
    Event {
        group: group.to_string(),
        transition,
        proposal,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DAY_MS, GroupInput, HOUR_MS, Kind, LiveGroup, LivePressure, MaxChange, Run, Shadow,
        Verdict, evaluate_group, flap_suppressed,
    };

    const GIB: u64 = 1 << 30;
    const TOTAL: u64 = 47 * GIB;
    const NOW: u64 = 30 * DAY_MS;

    /// A clean run of job `k` that ran for `run_ms` at `conc` concurrent group runs.
    fn run(limit: u32, conc: f64, end: u64, run_ms: u64, wait_ms: u64) -> Run {
        Run {
            group: "g".into(),
            job_key: Some("k".into()),
            outcome: "ok".into(),
            enq: end - run_ms - wait_ms,
            start: Some(end - run_ms),
            end,
            limit: Some(limit),
            grp_conc: Some(conc),
            all_conc: Some(conc),
            grp_waiting: Some(if wait_ms > 0 { 1.0 } else { 0.0 }),
            max_rss: Some(2 * GIB),
            sys_mem_peak: Some(12 * GIB),
            ..Run::default()
        }
    }

    /// `n` one-minute runs over the last day at the limit, each queued 10 minutes.
    fn queued(limit: u32, n: u64) -> Vec<Run> {
        (0..n)
            .map(|i| {
                run(
                    limit,
                    f64::from(limit),
                    NOW - i * DAY_MS / n,
                    60_000,
                    600_000,
                )
            })
            .collect()
    }

    fn verdict(max: u32, runs: &[Run], changes: &[MaxChange]) -> Verdict {
        let g = GroupInput {
            name: "g",
            max,
            runs: runs.iter().collect(),
            changes,
        };
        evaluate_group(&g, TOTAL, NOW)
    }

    fn proposed(v: &Verdict) -> (Kind, u32, u32, bool) {
        match v {
            Verdict::Propose(p) => (p.kind, p.from, p.to, p.urgent),
            Verdict::Hold(why) => panic!("expected a proposal, held: {why}"),
        }
    }

    #[test]
    fn memory_bound_group_gets_a_note_not_an_increase() {
        let mut runs = queued(1, 20);
        for r in &mut runs {
            r.max_rss = Some(19 * GIB);
            r.sys_mem_peak = Some(30 * GIB);
        }
        assert_eq!(proposed(&verdict(1, &runs, &[])), (Kind::Note, 1, 1, false));
    }

    #[test]
    fn a_few_big_runs_do_not_make_a_group_memory_bound() {
        // Like docker-integration on 2026-12-23: 2 GiB runs with an 18 GiB one now and
        // then, on a system that peaks at 14 GiB, or 24 GiB one time in five.
        let with_big = |every: usize| {
            let mut runs = queued(1, 40);
            for (i, r) in runs.iter_mut().enumerate() {
                r.sys_mem_peak = Some(if i % 5 == 0 { 24 } else { 14 } * GIB);
                if i % every == 0 {
                    r.max_rss = Some(18 * GIB);
                }
            }
            verdict(1, &runs, &[])
        };
        // Big in 15% of runs: a big one rarely meets a high peak, but it's reported.
        let v = with_big(7);
        assert_eq!(proposed(&v), (Kind::Trial, 1, 2, false));
        let Verdict::Propose(p) = v else {
            unreachable!("proposed() checked it")
        };
        assert_eq!(p.evidence.projected_peak_bytes, Some(32 * GIB));
        assert_eq!(p.evidence.projected_worst_bytes, Some(42 * GIB));
        assert_eq!(proposed(&with_big(1)), (Kind::Note, 1, 1, false));
    }

    #[test]
    fn queueing_with_room_but_no_throughput_data_is_a_trial() {
        let runs = queued(1, 20);
        assert_eq!(
            proposed(&verdict(1, &runs, &[])),
            (Kind::Trial, 1, 2, false)
        );
    }

    #[test]
    fn no_queueing_means_no_increase() {
        let runs: Vec<Run> = (0..20)
            .map(|i| run(1, 1.0, NOW - i * HOUR_MS, 60_000, 0))
            .collect();
        assert_eq!(verdict(1, &runs, &[]), Verdict::Hold("limit does not bind"));
    }

    #[test]
    fn measured_gain_above_the_bar_is_an_increase() {
        let mut runs = queued(2, 20);
        runs.extend((0..10).map(|i| run(2, 1.0, NOW - i * HOUR_MS, 60_000, 0)));
        assert_eq!(
            proposed(&verdict(2, &runs, &[])),
            (Kind::Increase, 2, 3, false)
        );
    }

    #[test]
    fn runs_that_slow_down_more_than_the_slot_adds_get_a_decrease() {
        let mut runs: Vec<Run> = (0..10)
            .map(|i| run(2, 1.0, NOW - i * HOUR_MS, 100_000, 0))
            .collect();
        runs.extend((0..10).map(|i| run(2, 2.0, NOW - i * HOUR_MS, 300_000, 0)));
        assert_eq!(
            proposed(&verdict(2, &runs, &[])),
            (Kind::Decrease, 2, 1, false)
        );
    }

    /// Ten one-minute runs alone and ten in pairs, the first `failed` of each failing.
    fn with_failures(alone: usize, paired: usize) -> Vec<Run> {
        let mut runs = Vec::new();
        for (conc, failed) in [(1.0, alone), (2.0, paired)] {
            for (i, end) in (0..10).map(|i| (i, NOW - i as u64 * HOUR_MS)) {
                let mut r = run(2, conc, end, 60_000, 0);
                if i < failed {
                    r.outcome = "failed".into();
                }
                runs.push(r);
            }
        }
        runs
    }

    #[test]
    fn failures_that_rise_with_concurrency_get_a_decrease() {
        let v = verdict(2, &with_failures(0, 8), &[]);
        assert_eq!(proposed(&v), (Kind::Decrease, 2, 1, false));
        let Verdict::Propose(p) = v else {
            unreachable!("proposed() checked it")
        };
        assert_eq!(p.evidence.failure_flips, Some([8, 0]));
    }

    #[test]
    fn failures_unrelated_to_concurrency_do_not_get_a_decrease() {
        // Broken either way, and a rise too small for ten runs to tell from noise.
        for (alone, paired) in [(8, 8), (1, 3)] {
            assert_eq!(
                verdict(2, &with_failures(alone, paired), &[]),
                Verdict::Hold("limit does not bind"),
                "{alone}/10 alone, {paired}/10 paired"
            );
        }
    }

    /// Runs of `job` in time order, `(concurrency, ok)`, the last one ending at `NOW`.
    fn history(job: &str, runs: &[(f64, bool)]) -> Vec<Run> {
        let age = |i: usize| (runs.len() - 1 - i) as u64 * 60_000;
        runs.iter()
            .enumerate()
            .map(|(i, (conc, ok))| {
                let mut r = run(2, *conc, NOW - age(i), 60_000, 0);
                r.job_key = Some(job.into());
                r.outcome = if *ok { "ok" } else { "failed" }.into();
                r
            })
            .collect()
    }

    #[test]
    fn rerunning_a_broken_test_is_not_blamed_on_concurrency() {
        // e2e-chrome on 2026-12-22: other jobs passed alone, and one broken test was
        // rerun, failing alone and in pairs.
        let mut runs = history("healthy", &[(1.0, true); 30]);
        runs.extend(history(
            "broken",
            &[
                (1.0, false),
                (2.0, false),
                (2.0, false),
                (1.0, false),
                (2.0, false),
                (2.0, false),
                (2.0, false),
            ],
        ));
        assert_eq!(verdict(2, &runs, &[]), Verdict::Hold("limit does not bind"));

        // Broken while it happened to run in pairs only: one breakage, not nine.
        let mut rerun = vec![(1.0, true); 9];
        rerun.extend([(2.0, false); 9]);
        let runs = history("k", &rerun);
        assert_eq!(verdict(2, &runs, &[]), Verdict::Hold("limit does not bind"));
    }

    #[test]
    fn code_broken_and_fixed_between_runs_is_not_blamed_on_concurrency() {
        // fast-gate on 2026-12-20: of seven jobs that went from failing to passing while
        // the crowding changed, five happened to fail in the more crowded run.
        let mut runs = Vec::new();
        for (i, crowded_failed) in [true, true, false, true, true, false, true]
            .into_iter()
            .enumerate()
        {
            let (first, then) = if crowded_failed {
                (2.0, 1.0)
            } else {
                (1.0, 2.0)
            };
            runs.extend(history(&format!("job{i}"), &[(first, false), (then, true)]));
        }
        assert_eq!(verdict(2, &runs, &[]), Verdict::Hold("limit does not bind"));
    }

    #[test]
    fn a_flaky_job_that_overlaps_more_is_not_blamed_on_concurrency() {
        // Each job fails equally often alone and in pairs, but the flaky one is mostly
        // paired and the stable one mostly alone.
        let flaky = |conc| [(conc, false), (conc, true)];
        let mut mostly_paired = flaky(1.0).to_vec();
        mostly_paired.extend((0..10).flat_map(|_| flaky(2.0)));
        let mut mostly_alone = vec![(1.0, true); 20];
        mostly_alone.extend([(2.0, true); 2]);
        let mut runs = history("flaky", &mostly_paired);
        runs.extend(history("stable", &mostly_alone));
        assert_eq!(verdict(2, &runs, &[]), Verdict::Hold("limit does not bind"));
    }

    #[test]
    fn a_job_that_only_fails_in_pairs_is_caught_among_healthy_ones() {
        let on_and_off: Vec<_> = (0..8).flat_map(|_| [(1.0, true), (2.0, false)]).collect();
        let mut runs = history("contended", &on_and_off);
        runs.extend(history("healthy", &[(1.0, true); 30]));
        assert_eq!(
            proposed(&verdict(2, &runs, &[])),
            (Kind::Decrease, 2, 1, false)
        );
    }

    /// Runs three times slower in pairs than alone, with `others(paired, i)` runs of
    /// other groups alongside the `i`-th run.
    fn slower_in_pairs(others: impl Fn(bool, u32) -> f64) -> Vec<Run> {
        let mut runs = Vec::new();
        for (conc, run_ms) in [(1.0, 100_000), (2.0, 300_000)] {
            for i in 0..10 {
                let mut r = run(2, conc, NOW - u64::from(i) * HOUR_MS, run_ms, 0);
                r.all_conc = Some(conc + others(conc > 1.5, i));
                runs.push(r);
            }
        }
        runs
    }

    #[test]
    fn slowdown_explained_by_other_groups_is_a_note_not_a_decrease() {
        // Other groups' load is there exactly when the runs are slow.
        let runs = slower_in_pairs(|paired, _| if paired { 0.5 } else { 0.0 });
        let v = verdict(2, &runs, &[]);
        assert_eq!(proposed(&v), (Kind::Note, 2, 2, false));
        let Verdict::Propose(p) = v else {
            unreachable!("proposed() checked it")
        };
        assert_eq!(p.rule, "slowed by other groups' load, not this group's");
    }

    #[test]
    fn unrelated_load_from_other_groups_does_not_excuse_a_slowdown() {
        // Other groups come and go regardless of how fast the runs are.
        let runs = slower_in_pairs(|_, i| f64::from(i % 2));
        assert_eq!(
            proposed(&verdict(2, &runs, &[])),
            (Kind::Decrease, 2, 1, false)
        );
    }

    #[test]
    fn memory_pressure_at_the_limit_decreases_even_while_settling() {
        let mut runs = queued(2, 20);
        for r in runs.iter_mut().take(2) {
            r.psi_mem_full = Some(15.0);
        }
        let changes = [MaxChange {
            ts: NOW - 60_000,
            old: Some(1),
            new: Some(2),
        }];
        assert_eq!(
            proposed(&verdict(2, &runs, &changes)),
            (Kind::Decrease, 2, 1, true)
        );
    }

    #[test]
    fn oom_kills_count_only_when_the_machine_was_out_of_memory() {
        let killed_at = |sys_mem_peak| {
            let mut runs = queued(2, 20);
            runs[0].oom_kills = Some(2);
            runs[0].sys_mem_peak = Some(sys_mem_peak);
            verdict(2, &runs, &[])
        };
        assert_eq!(proposed(&killed_at(45 * GIB)), (Kind::Decrease, 2, 1, true));
        // Half the RAM free: a test hit its own cgroup's limit, so nothing changes
        // compared to the same runs without the kills.
        let capped = killed_at(24 * GIB);
        assert_eq!(proposed(&capped), (Kind::Trial, 2, 3, false));
        let Verdict::Propose(p) = capped else {
            unreachable!("proposed() checked it")
        };
        assert_eq!((p.evidence.incidents, p.evidence.oom_incidents), (0, 0));
        assert_eq!(p.evidence.req_bytes, {
            let Verdict::Propose(clean) = verdict(2, &queued(2, 20), &[]) else {
                panic!("clean runs propose a trial")
            };
            clean.evidence.req_bytes
        });
    }

    #[test]
    fn routine_changes_wait_for_runs_at_the_new_limit() {
        let runs = queued(1, 20);
        let changes = [MaxChange {
            ts: NOW - HOUR_MS,
            old: Some(2),
            new: Some(1),
        }];
        assert_eq!(
            verdict(1, &runs, &changes),
            Verdict::Hold("settling after a change")
        );
    }

    #[test]
    fn repeated_reversals_suppress_until_the_penalty_decays() {
        let flip = |minute: u64, old, new| MaxChange {
            ts: minute * 60_000,
            old: Some(old),
            new: Some(new),
        };
        let changes = [
            flip(0, 1, 2),
            flip(30, 2, 1),
            flip(60, 1, 2),
            flip(90, 2, 1),
        ];
        assert!(!flap_suppressed(&changes[..2], 30 * 60_000));
        assert!(flap_suppressed(&changes, 90 * 60_000));
        assert!(!flap_suppressed(&changes, 210 * 60_000));
    }

    #[test]
    fn shadow_needs_sustained_evidence_and_backs_off_after_expiry() {
        let demand = queued(1, 20);
        let mut shadow = Shadow::default();
        let mut log = Vec::new();
        // Evidence present on even hours only for ten hours (a flapping signal), then
        // steadily, then gone, then back.
        let schedule = (0..10)
            .map(|h| (h, h % 2 == 0))
            .chain([
                (10, true),
                (11, true),
                (12, true),
                (13, true),
                (14, false),
                (15, false),
            ])
            .chain([(16, true), (17, true), (18, true), (39, true)]);
        for (hour, present) in schedule {
            let runs = if present {
                demand.iter().collect()
            } else {
                Vec::new()
            };
            let g = GroupInput {
                name: "g",
                max: 1,
                runs,
                changes: &[],
            };
            for e in shadow.evaluate(&[g], TOTAL, NOW + hour * HOUR_MS) {
                log.push((hour, e.transition, e.proposal.kind));
            }
        }
        assert_eq!(
            log,
            [
                (12, "suggest", Kind::Trial),
                (15, "expire", Kind::Trial),
                (39, "suggest", Kind::Trial),
            ]
        );
    }

    #[test]
    fn live_stalls_twice_in_a_row_target_the_heaviest_group_at_its_limit() {
        let mut shadow = Shadow::default();
        let groups = [
            LiveGroup {
                name: "a",
                max: 2,
                running: 2,
                running_rss: 10 * GIB,
            },
            LiveGroup {
                name: "b",
                max: 3,
                running: 3,
                running_rss: 20 * GIB,
            },
            LiveGroup {
                name: "c",
                max: 4,
                running: 1,
                running_rss: 30 * GIB,
            },
        ];
        let stalled = LivePressure {
            mem_full_pct: Some(20.0),
            mem_level: None,
        };
        assert_eq!(shadow.live(stalled, &groups, NOW), []);
        assert_eq!(shadow.live(LivePressure::default(), &groups, NOW), []);
        assert_eq!(shadow.live(stalled, &groups, NOW), []);
        let events = shadow.live(stalled, &groups, NOW);
        let got: Vec<_> = events
            .iter()
            .map(|e| (e.group.as_str(), e.proposal.from, e.proposal.to))
            .collect();
        assert_eq!(got, [("b", 3, 2)]);
    }
}
