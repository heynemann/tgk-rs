# Concurrency suggestions: research and redesign

Status: research only; no code changed. Written 2026-12-21 against tgk at `ff329ae`.

Question: why do tgk's `group.<g>.max` suggestions flip between "increase" and
"decrease" within minutes, and what would a suggestion engine that actually helps
users use their machine look like?

Short answer: the current engine re-decides every 30 s from a 5-minute *average
utilization* window, sizes its steps with *mean* per-run cost, has no stabilization
or decision memory, and blames whichever group is hottest *at that instant*. Every
mature controller surveyed below (Kubernetes HPA/VPA, Netflix concurrency-limits,
Buck2, Bazel, systemd-oomd, senpai, AWS/GCP/Azure rightsizing) avoids each of those.
The redesign below drives suggestions from **per-run outcomes over days**, uses
**saturation** (stall/pressure) instead of utilization, sizes increases against a
**memory envelope built from per-run peaks**, stabilizes with **HPA-style sustained
evidence, settle periods, direction locks and flap damping**, and verifies accepted
changes before trusting them.

How to read this document: §1–§2 are the evidence and diagnosis, §3 the field
survey, §4–§7 the proposal. Appendices A–D are the full source notes with
line-pinned primary citations; each appendix's internal `§n` references point to its
own sections. Claims marked **[INFERENCE]** are reasoning, not citations.

---

## 1. Evidence from this machine

Machine: 28 logical CPUs, 47 GiB RAM, 64 GiB swap, WSL2 kernel 6.18 (PSI enabled:
`/proc/pressure/{cpu,memory,io}` present). Data: `~/.local/state/tgk/state.db`,
read-only, 401 history rows and 27 audit rows covering 2026-12-20 15:57 →
2026-12-21 12:46 (about 21 h).

### 1.1 The flip-flop is in the audit log

`group.docker-integration.max` over 21 h, from the `audit` table:

`1 → 2 → 3 → 2 → 1 → 2 → 1 → 2 → 1 → 2 → 1 → 2`

The changes alternate between TUI accepts and `tgk config set` from the CLI:
the user and the engine disagree. `fast-gate` was walked 1 → 8 by hand, then back
down 8 → 7 → 6 → 5 → 4 → 3 → 4.

### 1.2 Replaying the current rules reproduces it

A replay of `evaluate_suggestions` (`src/server/state.rs:904`) over the recorded
runs (system load reconstructed as background + Σ running runs' recorded
`avg_cpu`/`max_rss`; background assumed 3 cores and 10 GiB **[INFERENCE]**;
suggestions assumed answered after 2 min):

| | Count |
|---|---|
| Suggestions in 21 h | 21 (docker-integration +1 ×10, −1 ×4; fast-gate −1 ×4, +1 ×2; e2e-chrome +1 ×1) |
| Direction reversals for the same group within 30 min | 3 |
| Example | docker-integration **+1 at 17:19:57, −1 at 17:29:57**, i.e. exactly when the 10-minute cooldown ended. The real audit shows 2→3 at 17:29:32 and 3→2 at 17:32:42. |
| Decreases that blamed a group other than the biggest memory user | 3 of 8 |

The mechanism in the 17:19 case: runs queued while the 5-minute average looked idle
(the waiting ~14 GiB run had not started yet), +1 admitted it, and memory crossed 85%.

The replay also shows the decrease "spraying": with swap growing, the −1 goes to
fast-gate at 16:46:27 and, because fast-gate is now cooling, to docker-integration
30 s later, for the same condition.

### 1.3 What the run history says about the real constraints

| Group | Runs | Run p50 / p95 | Process-tree CPU p50 / p95 (100 = 1 core) | Peak RSS p50 / p95 | Queue wait |
|---|---|---|---|---|---|
| docker-integration | 127 | 157 s / 505 s | 414% / 864% | **14.3 GiB / 19.0 GiB** | p95 471 s; ≈212 min/day |
| fast-gate | 218 | 26 s / 848 s | 62% / 544% | 1.2 GiB / 9.4 GiB | ≈4 min/day |
| e2e-chrome | 55 | 35 s / 294 s | 83% / 124% | 1.7 GiB / 13.8 GiB | ≈0 |

- **Memory, not CPU, binds docker-integration.** Three concurrent runs at p50 is
  43 GiB of a 47 GiB machine before Docker containers (not in the process tree,
  Appendix A §6) and the IDE. The current engine's +1 check uses the 30-day
  *mean* of peaks across all commands (`AVG(max_rss)`, `src/server/db.rs:272`).
- **Groups mix very different commands.** fast-gate holds `make fast`, `make gate`,
  `bin/lint`, and a hep-tools workflow whose runs take 5–15 min. Group-level
  averages are meaningless without a per-command key.
- **Contention is measurable but noisy.** Same command, by machine-wide concurrency
  (median run time): `make fast` 22 s alone → 40 s with ≥3 other runs;
  `make gate-release` 150 s → 198 s; `make gate` 31 s → 219 s. Small samples, and
  failed runs end early.
- **Concurrency can be reconstructed from history.** Each run's time-averaged
  in-group and machine-wide concurrency can be computed exactly from
  `started_ms`/`ended_ms` overlaps (Little's law, sample-path form; Appendix C §1).
  No new data is needed to bootstrap.
- **Sampling blind spots** (Appendix A §5): sysinfo reports 0 CPU for a process until its
  second refresh, so compiler/test processes shorter than ~4 s are invisible, and
  summing RSS over a process tree double-counts shared pages. Verified in the
  sysinfo 0.40.5 source tgk builds against (`compute_cpu_usage` returns early while
  `old_utime == 0 && old_stime == 0`).

### 1.4 What the proposed rules (§5) say about the same data

Memory envelope = ⌊0.67 × RAM / (1.15 × p90 per-run peak)⌋ (Bazel budget, VPA
sizing; §5.3). Slope = Theil–Sen fit of job-normalized log run time against the
concurrency each run saw, with Sen's 90% CI (Appendix C §2.4).

| Group | Demand | Memory envelope | Slowdown per extra concurrent run | Verdict |
|---|---|---|---|---|
| docker-integration | ≈212 queued min/day | 21.6 GiB per run → **1** | +6% machine-wide (90% CI +2…+10%) | No increase. Real demand, so say *why*: "queues 3.5 h/day, but one run peaks at ~19 GiB". Measure memory properly (cgroup `memory.peak`/PSS) before trusting the envelope, because tree-RSS overcounts. |
| fast-gate | ≈4 queued min/day | **3** | +3% in-group (CI −4…+10%), not significant | Nothing to suggest: no demand, no evidence of harm. The envelope only blocks increases, so max 4 stays. |
| e2e-chrome | none | **3** | n/a (never ran concurrently) | Nothing to suggest. |

Result: **zero** routine suggestions over the same 21 h, versus 21 from the current
rules, plus one explained "memory-bound" note for docker-integration. A decrease
would come only from hard evidence: memory stalls (PSI) or OOM while 2 ran.

---

## 2. Root causes in the current engine

Current rules: `src/server/state.rs:904-986`, evaluated every 30 s
(`src/server/mod.rs:170`) over 2 s samples in a 5-minute deque.

| # | Defect | Where | Principle it violates |
|---|---|---|---|
| R1 | The action changes the measured signal, and nothing predicts the post-change state. "Idle" partly *exists because* the group is throttled. | `propose_increases` | On-off control oscillates without a dead zone ([Åström & Murray §1.6][fbs]). HPA refuses changes whose recomputed ratio would reverse direction ([replica_calculator.go L150-L160][hpa-flip]). |
| R2 | Step sized with the **mean** per-run cost; real peaks are several times higher. | `machine_share_per_run`, `db.rs:272` | VPA sizes on p90 + 15% and per-interval **peaks** ([config.go L125-L135][vpa-cfg], [container.go L150-L203][vpa-mem-peak]). |
| R3 | 5-minute window ≲ one run's phases and shorter than the effect delay of a change. | `WINDOW_MS` | A decision window must be ≥ 2× the measured response time with a minimum sample count ([WindowedLimit][cl-win-sample]). Gunther requires steady-state windows (Appendix C §2.1). |
| R4 | Level-triggered every 30 s; no requirement that the recommendation persisted. | `evaluate_suggestions` | HPA acts on max/min over a stabilization window ([horizontal.go L1259-L1314][hpa-stab]). Borgmon requires ≥ 2 evaluation cycles ([SRE ch.10][sre-pa]). |
| R5 | Cooldown is per group, direction-blind, starts at **creation**, and doesn't reset the evidence window at the change. | `suggestion_cooling` | VPA's updater waits 12 h and needs a ≥10% change outside its bounds ([update_priority_calculator.go][vpa-upd]). GCP gives no new recommendation within 24 h of a change (Appendix D §1.2). |
| R6 | No memory: a dismissed suggestion returns unchanged in 10 min; reversals carry no penalty. | `dismiss_suggestion` | RFC 2439 flap damping: cumulative, decaying penalty with suppress/reuse thresholds ([§4.3][rfc2439-43]). After a first override, 87.9–99.9% of repeats are overridden too ([Ancker 2017][ancker]). |
| R7 | Decrease target = hottest group *right now*, even if it isn't at its max, isn't the memory user, or the load is the IDE or Docker. | `propose_decrease` | SRE: alert on symptoms; act on causes only when "very definite, very imminent" ([SRE ch.6][sre-mon]). |
| R8 | One waiter in one 2 s sample anywhere in 5 min counts as demand, and *every* qualifying group gets +1 in the same tick, each assuming all the headroom. | `propose_increases` | Netflix AIMD/Vegas/Gradient2 never grow a limit that isn't binding (`inflight*2 ≥ limit`; [AIMD][cl-aimd-upd], [Vegas][cl-vegas-update], [Gradient2][cl-g2-update]). |
| R9 | Utilization is treated as harm (CPU > 90% → decrease); swap *level* growth is a trigger. | thresholds | USE method: saturation, not utilization, indicates a problem ([Gregg][use]). PSI measures stall time directly ([psi.rst][psi-a]). The swap level ratchets and never comes back down (Appendix A §3.2). |
| R10 | No confidence: 2 runs of history are treated like 200; memory thresholds mean different things on Linux and macOS. | — | VPA scales bounds by `(1 + m/confidence)^e` ([estimator.go L180-L205][vpa-conf]). sysinfo's macOS `used_memory` is not `total − available` (Appendix A §5). |

---

## 3. What the field does

| System | Decision signal | Anti-flap mechanism | Source |
|---|---|---|---|
| Kubernetes HPA | metric/target ratio | ±10% dead band; scale-down acts on the **max** recommendation of the last 300 s; skips changes that would reverse direction | [horizontal.go][hpa-stab], [replica_calculator.go][hpa-flip] |
| Kubernetes VPA | decaying histograms (24 h half-life); CPU p90, memory per-day peaks | +15% margin; bounds widen with short history; acts only outside bounds, or after 12 h with ≥10% change; OOM fast path ×1.2 | [config.go][vpa-cfg], [estimator.go][vpa-conf], [updater][vpa-upd], [OOM][vpa-oom] |
| Netflix concurrency-limits | latency inflation (queueing), not utilization | no growth unless the limit is binding; Vegas α…β dead band; Gradient2 smoothing 0.2 | [AIMD][cl-aimd-upd], [Vegas][cl-vegas-update], [Gradient2][cl-g2-update] |
| Buck2 resource control | cgroup memory PSI `full` | enter "decrease" at 5 s avg > 10, leave only when 5 s and 30 s avg < 5; wake ≤ 1 per 3 s; unknown job assumed min(1 GB, cap/5) | Appendix C §3.5 |
| Bazel | per-action CPU/RAM estimates | admit only if estimates fit 0.67 × RAM; CPU over-commit ratio 0.6 | Appendix C §3.4 |
| GNU make `-l` / Ninja `-l` | load | make adds a backlog correction (weights 0.25) because load lags | Appendix C §3.2–3.3 |
| systemd-oomd / oomd | memory PSI `full` avg10 | must exceed 60% continuously for 30 s; 15 s post-action delay ("pressure counters are lagging") | Appendix A §2.5 |
| senpai | integral of PSI `total` | probe slowly (≤1% per step, after a grace period), back off immediately and hard | Appendix A §2.5 |
| AWS / GCP / Azure rightsizing | days of history (14 / 8 / 7 d), percentiles + headroom | daily refresh; GCP waits 24 h after a change; Azure snooze 1/7/30/90 d, dismiss until reactivated, system-verified completion | Appendix D §1 |
| BGP route-flap damping | flap events | penalty per flap, exponential decay; suppress ≥ cutoff, reuse ≤ reuse threshold; half-life ≫ flap period | [RFC 2439][rfc2439-43], [RFC 7196][rfc7196-6] |

Build/test tools mostly pick static counts (Jest cores−1, Playwright 50% of CPUs,
Cargo/Gradle all CPUs; Appendix C §3.1). So **a single test run often already uses
the whole CPU**, and two concurrent runs are oversubscribed by design. For such
groups the binding constraints are memory, I/O, ports, browsers and databases, which
is another reason CPU-utilization thresholds give poor advice.

---

## 4. Design principles for tgk

1. **Decide on outcomes over days, not utilization over minutes.** Per-run
   duration, wait and failure at each concurrency level are what the user cares
   about. The 2 s system samples feed the dashboard and the safety path only.
2. **Saturation, not utilization.** Linux: PSI `some`/`full`. macOS:
   `kern.memorystatus_vm_pressure_level`, swap-in/decompression *rates*, and the
   run-queue load average. Never "CPU > 90%" or swap *level* as harm.
3. **Peaks and percentiles with margins, per command.** p90 of per-run peak memory
   × 1.15, per job key (group + normalized command + cwd).
4. **Demand must be real and the limit binding** before any increase.
5. **Asymmetric costs.** On a laptop, oversubscription (thrashing, flaky e2e, a
   sluggish IDE) hurts immediately; queueing only delays. Increases need long,
   sustained evidence. Decreases get a fast path **only** for hard pressure.
6. **Stabilize and remember.** Sustained evidence, a settle period after any change,
   an opposite-direction lock, dismissal memory, flap damping.
7. **One change at a time, machine-wide**, so effects are attributable. Verify it,
   then keep or revert with numbers.
8. **Fewer, explained suggestions.** No suggestion beats a noisy one. Show the
   evidence, the expected effect, and when a dismissed suggestion would come back.

---

## 5. Proposed design

### 5.1 Signals

| Purpose | Linux | macOS | Fallback |
|---|---|---|---|
| Memory saturation (safety path) | `/proc/pressure/memory` `full`/`some`, via `total` deltas | `kern.memorystatus_vm_pressure_level` (1/2/4, kernel hysteresis built in) | `/proc/vmstat` `pswpin`, `pgscan_direct`, `allocstall_*` rates |
| CPU saturation | `/proc/pressure/cpu` `some` | Mach `HOST_LOAD_INFO` 5/30/60 s run-queue load ÷ P-cores (macOS load counts runnable threads only) | `/proc/stat` `procs_running` |
| IO saturation | `/proc/pressure/io` | — | — |
| Memory headroom | `MemAvailable` | `kern.memorystatus_level` (% free) | — |
| Per-run CPU | root `utime+stime+cutime+cstime` (includes reaped children), or cgroup `cpu.stat` | `proc_pid_rusage` incl. `ri_child_*` | today's sampled tree sum |
| Per-run memory peak | cgroup `memory.peak` if the run gets its own scope; else tree sum (overcounts shared pages) | sum of `ri_phys_footprint` | `ru_maxrss` at exit |
| Docker | `docker-*.scope` cgroups, charged to overlapping runs | Engine API stats; the VM is capped by Docker Desktop's limits | system-level regression (§5.2) |

Exact files, units and caveats: Appendix A §7. Every Linux signal is a small
`std::fs::read`. macOS needs `sysctlbyname`, `host_statistics64` and
`proc_pid_rusage` via `libc` (sysinfo already links it). PSI may be absent: probe at
startup, and treat missing as *unknown*, not *no pressure*.

### 5.2 Per-run data (new `history` columns)

Each is O(1) per run: snapshot a cumulative counter at start, subtract at end.
Implemented as listed (`src/server/db.rs` `HISTORY_COLUMNS`); rows written before the
columns existed are backfilled at server start where the last column says so.

| Column | Meaning | Backfillable |
|---|---|---|
| `job_key` | FNV-1a of (group, checkout, normalized command); git worktrees map to their main checkout | yes (worktrees deleted since fall back to their own path) |
| `limit_at_start` | group max when the run started | yes, from `audit` |
| `grp_conc`, `all_conc` | time-averaged running runs (same group / all groups) during the run, the run itself included | yes, by sweeping intervals |
| `grp_waiting` | time-averaged waiters in the group during the run | yes |
| `cpu_ms` | CPU time of the child and its reaped descendants, from `wait4` rusage in the CLI | no |
| `sys_mem_peak` | peak system memory in use (total − available) while the run ran; includes Docker, the IDE and other groups | no |
| `psi_cpu_some`, `psi_mem_some`, `psi_mem_full`, `psi_io_full` | stall % over the run (Δtotal/Δt between 2 s samples) | no; NULL on macOS |
| `mem_level_max` | max macOS pressure level during the run | no; NULL on Linux |
| `oom_kills` | OOM kills anywhere on the system (`/proc/vmstat oom_kill`) during the run, including kills by a cgroup's own memory limit | no; NULL on macOS |

Per-run peak memory stays the sampled process-tree RSS (`max_rss`). Summing PSS from
`smaps_rollup` instead measured 335 ms per pass over 146 processes on the WSL2 machine
from §1, too slow for a 2 s tick; a cgroup per run (phase 5) gives `memory.peak` for free.

Optional: a 30 s `load_buckets` table (system busy cores, memory, PSI, running count
per group). A non-negative least-squares fit then gives each group's *marginal*
system cost per extra run, which captures Docker and other out-of-tree load without
attribution (Appendix C §7.2, §7.8).

### 5.3 Decision rules

Evaluated per group when it has ≥ 5 new finished runs or every 1 h, not every 30 s.
The 2 s sampler only feeds the safety path.

**Hold** is the default. Then:

**Increase `m → m+1`**, only if all of these hold:
1. *Demand*: queue wait-time over the lookback (7 d) ≥ 10 min/day, **and** the group
   was at its limit with waiters for ≥ 20% of its busy time (the limit binds).
2. *Memory envelope*: `(m+1) × req ≤ 0.67 × RAM − baseline − P90(other tgk memory)`,
   where `req = 1.15 × P90(per-run peak)` per job key, with ×1.2 after an OOM and
   `min(1 GiB, 0.2 × budget)` for unseen jobs. Baseline = median used memory with
   no tgk runs active.
3. *Throughput gain* (when two concurrency bands have ≥ 5 clean runs each): the
   lower 90% bound of `((m+1)/m)·e^(−s) − 1` is ≥ +10%, where `s` is the Theil–Sen
   slope of job-normalized log duration against in-group concurrency.
   With less data: a **trial** suggestion (§5.5).
4. *No hard-pressure incident* attributable to the group in 7 d, and no failure-rate
   rise at higher concurrency (below).

**Decrease, safety path** (bypasses settle and locks; max once per 24 h per group;
never below 1):
- Linux: PSI `memory full` ≥ 10% during ≥ 2 runs that ran with others in the group, while
  system memory in use peaked at ≥ 85% of RAM. Stalls inside a cgroup's own memory limit
  count towards PSI too: 0.5.0 blamed overlapping for tests thrashing in capped scopes
  with 11 GiB free, one of which stalled most when it ran alone.
- macOS: pressure level ≥ 2 (warning) during ≥ 2 such runs.
- Any OOM kill during such a run while system memory in use peaked at ≥ 90% of RAM.
  Below that, a cgroup hit its own limit (a container, a `systemd-run` scope), which
  says nothing about concurrency.
- Target: the group at its limit with the largest `running × req`, not the hottest
  CPU user.

**Decrease, throughput path**: confidently retrograde (`s_lo ≥ ln(m/m−1)`, so one
fewer slot gives at least equal throughput), or failures rising with concurrency.

The failure test looks at back-to-back runs of one job where the outcome flipped *and*
the crowding changed between `m` and fewer. If concurrency doesn't matter, the flips go
either way equally often; a one-sided 1% sign test must reject that (7 of 7 flips, 10 of
11). Most failures are broken code, so failure *rates* mislead: 0.3.0 and 0.3.1 compared
them (Wilson intervals, Appendix C §7.3) and blamed concurrency for one broken test being
rerun.

**Machine-wide, not group**: if slowdown correlates with *other* groups' load more
than with this group's, emit no group change. Show one note naming the busy groups
instead.

**Arbitration**: at most one non-safety suggestion pending machine-wide. When
several groups qualify, pick the highest `wait-hours saved / req`, then re-evaluate
the rest against the reduced headroom.

Groups that gate a fixed external pool (browsers, emulators, ports): no
throughput-based increases. The failure-rate test is the signal, as Buck2 does with
local resource pools (Appendix C §7.7).

### 5.4 Stabilization and memory

| Mechanism | Rule | Anchored on |
|---|---|---|
| Sustained evidence | A rule must hold at every evaluation for ≥ 2 h spanning ≥ 3 busy periods before a suggestion appears. Memory stalling right now: 4 checks in a row, 30 s apart. | HPA stabilization window; Borgmon ≥ 2 cycles; SRE 1/12 multi-window |
| Settle | After **any** change to `max` (accepted, manual, CLI), the group's evidence restarts. No routine suggestion until ≥ 10 runs completed at the new value (cap 7 d → "inconclusive"). | GCP 24 h; VPA 12 h dwell |
| Direction lock | No opposite-direction routine suggestion until the change is verified (§5.5). The safety path and the revert verdict are the only exceptions. | HPA no-flip rule |
| Dismiss memory | Store `(group, direction, to, evidence snapshot)`. Re-suggest only if the evidence doubles (e.g. wait/day ≥ 2×), `max` changes, or the backoff expires: 1 d → 3 d → 7 d. | RFC 2439; Ancker 2017; Azure postpone |
| Flap damping | +1000 penalty per reversal or manual undo within 24 h; 1 h half-life; suppress at ≥ 2000, reuse at ≤ 750. While suppressed, show one "no stable setting found for X; keeping max N" note. | RFC 2439 / RFC 7196 |
| Expiry | An active suggestion whose rule has been false for 2 h disappears silently; if the evidence returns, it is a new suggestion. | Prometheus `keep_firing_for`; SRE reset time |
| Rate cap | ≤ 1 visible per group; ≤ 3 new non-safety suggestions per day. | SRE "a few times a day"; Ancker −30% acceptance per extra alert |

### 5.5 Lifecycle and presentation

```
(none) ──rule sustained, data sufficient, not suppressed──▶ ACTIVE
(none) ──hard pressure ×2 evaluations──────────────────────▶ ACTIVE (urgent)
ACTIVE ──rule false 2h──▶ EXPIRED          ACTIVE ──max changed──▶ OBSOLETE
ACTIVE ──d(reason)──▶ DISMISSED{snapshot}  ACTIVE ──s──▶ SNOOZED(1d|7d)
ACTIVE ──a──▶ APPLIED ──▶ VERIFYING{baseline}
VERIFYING ──≥10 runs, turnaround not worse──▶ VERIFIED (passive line)
VERIFYING ──turnaround p50 ≥15% worse, or failures ≥2× (≥3 more), or pressure──▶ REVERT suggestion
VERIFYING ──7d without 10 runs──▶ INCONCLUSIVE
```

Verification compares **turnaround** (wait + run), per job key. +1 concurrency
legitimately makes each run slower; what matters is whether commands finish sooner.

Message format (evidence, expected effect, re-show condition):

```
↑ e2e-chrome  max 2 → 3                    34 runs / 5 days · updated 6m ago
  Why     at limit with runs waiting 41% of busy time; wait p50 4m10s (p95 11m)
          one run peaks ~6.5 GiB (p90 ×1.15); 3 runs fit in the 31 GiB budget
  Expect  wait p50 4m → ~1m · turnaround p50 9m → ~6m · run time +8% (CI +2…+15%)
  [a]ccept  [s]nooze  [d]ismiss (returns only if wait doubles or max changes)  [?] why
```

```
✓ e2e-chrome  max 3 kept: 18 runs since accept, turnaround p50 9m → 6m10s (−31%)
↺ unit-rs  max 4 → 3 (revert): turnaround p50 +31%, run time +62%, same commands
```

Low-confidence suggestions are not shown at all. Focus-group users preferred
omission to confidence badges (Appendix D §2.5). "Collecting data (n/20 runs)" lives
in the `?` pane.

Protocol: `proto::Suggestion` (`src/proto.rs:188`) gains `kind`
(increase/decrease/revert/note), `state`, `evidence {window_ms, runs, observed[],
projected[]}`, `refreshed_ms`, `expires_ms` and the re-show rule. `dismiss` gains
an optional reason; `snooze` is new.

### 5.6 Defaults

All values are **[INFERENCE]** starting points, each anchored on a cited precedent.
Tune them from shadow-mode logs (§6).

| Parameter | Value |
|---|---|
| Evaluation | per group: every 5 finished runs or 1 h; safety path: every 30 s on 2 s samples |
| Lookback | 7 d (24 h decay half-life for percentiles) |
| Minimum data | ≥ 5 finished runs to suggest anything but safety decreases; ≥ 5 clean runs in two adjacent bands for a throughput verdict; ≥ 20 runs for "high" confidence |
| Demand | ≥ 10 min/day queued, and at-limit-with-waiters ≥ 20% of busy time |
| Memory budget / request | 0.67 × RAM (Bazel) / 1.15 × p90 peak (VPA) |
| Throughput bar | lower-bound gain ≥ +10% (Buck2/Vegas dead band) |
| Safety thresholds | Linux PSI mem full ≥ 10% (Buck2 "high"); macOS level ≥ warning |
| Settle / lock | ≥ 10 runs at the new value, cap 7 d |
| Dismiss backoff | 1 d → 3 d → 7 d, or evidence ×2, or max changed |
| Flap damping | 1000 per flap, 1 h half-life, suppress 2000, reuse 750 |
| Caps | 1 visible per group; 3 new per day; 1 trial machine-wide |

---

## 6. Implementation plan

Each phase is shippable on its own and is covered by a deterministic replay test over
recorded history (the harness behind §1.2/§1.4, ported to a Rust test fixture).

1. **Data.** *Done.* Add the §5.2 columns, backfill concurrency and `job_key` from
   existing rows, read PSI / macOS pressure on the 2 s tick, and record per-run
   deltas. Instead of root-only cumulative counters on the 2 s tick, the CLI reports
   the child's CPU time from `wait4` rusage at exit, which includes every reaped
   descendant however short-lived; the all-process refresh stays for the live display.
2. **Shadow mode.** *Done*, 0.3.0 to 0.4.0. Run the new evaluator and log would-be
   suggestions with evidence, without showing them: RFC 7196's "calculate but do not
   damp". The old rules were removed in 0.3.1. Real data changed three rules:
   - *Memory envelope:* one more run fits if P90 of (system memory peak of a run at the
     limit + peak of any run of the group), over all pairs, stays under 0.85 × RAM. The
     measured system peak already contains the baseline, Docker, the IDE and other
     groups, so it replaces `0.67 × RAM − baseline − P90(other tgk memory)`. Up to 0.4.0
     it added two high percentiles instead (P90 + 1.15 × P90), as if every run were a big
     one. Backtest on docker-integration, predicting two at once from 131 runs at max 1:
     48 GiB with the old sum, P50 21.6 / P90 36.1 GiB with the mix, and P50 21.0 / P90
     27.7 / max 34.8 GiB measured over 125 overlapping runs.
   - *Failures* are judged by back-to-back runs, not rates, and *OOM kills* count only
     when the machine was nearly out of memory (§5.3).
   - *Memory stalling right now* has to last 4 checks (about 2 minutes), not 2: a one
     minute stall at 11% on 2026-12-23 would have halved docker-integration's limit
     while it queued for hours.
3. **Cut over.** *Done* in 0.5.0 (`src/server/advisor.rs`). The rules feed the live
   suggestions, and their state is saved in SQLite, so a restart keeps pending and
   dismissed suggestions and the 2 h evidence clock (unless the server was down for
   more than 2 h). As in §5.4, except:
   - *Direction lock* is the settle rule (≥ 10 runs at a new `max`, capped at 7 d);
     post-change verification and revert verdicts wait for phase 4.
   - *Dead band:* a pending "one more fits" or "wouldn't fit" stands while the
     projection is within 5% of the budget, so a borderline group doesn't alternate.
   - *Notes* explain why a queueing group should stay as it is. They can only be
     dismissed, and give way to advice the user can act on.
   - Replayed over 30 h of real use: 480 evaluations, 4 events, no reversal.
4. **Lifecycle and UX.** Snooze, dismiss reasons, the `?` pane, verification and
   revert verdicts, and acceptance-rate tracking per rule (target ≈ 60% accepted,
   Bates 2003).
5. **Attribution (optional).** Per-run cgroup scopes via `systemd-run --user --scope`
   where a user manager exists (not in this WSL2 shell). Docker cgroup charging on
   Linux, the Engine API on macOS.

## 7. Limits and open questions

- **Low run volume.** Groups with a handful of runs per week will rarely get
  suggestions. That is intended: no suggestion beats a noisy one.
- **Workload drift.** Branch switches change run cost. Per-job keys, decaying
  percentiles and "inconclusive" verdicts mitigate it; they don't remove it.
- **Memory measurement.** Tree-summed RSS overstates multi-process runs; the §1.4
  docker-integration envelope of 1 may be too strict. Verify with cgroup
  `memory.peak` or PSS before relying on it.
- **macOS** has no stall percentages and Docker runs in a capped VM: expect fewer,
  lower-confidence decreases there.
- **WSL2**: PSI and MemTotal are scoped to the VM (default 50% of Windows RAM);
  Windows-side contention shows up only as steal.
- **Laptop sleep** inflates wall-clock durations; drop runs that span a suspend.
- **Small `max`** (≤ 2) means at most two concurrency bands; increases then rely on
  the envelope plus a trial, never on a USL extrapolation.

[ancker]: https://bmcmedinformdecismak.biomedcentral.com/articles/10.1186/s12911-017-0430-8
[use]: https://www.brendangregg.com/usemethod.html

---

# Appendices: source notes

## Appendix A: Contention signals for tgk concurrency suggestions (Linux + macOS)

_Section references (§n) in this appendix point to its own sections._

Scope: which OS signals tell tgk, sampling every 2 s on a developer laptop or workstation, that the machine is contended (saturated) rather than merely busy (utilized). Covers what each signal means, how to read it cheaply from Rust, and how the `sysinfo` 0.40.5 numbers tgk uses today are actually computed.

Conventions: **FACT** claims carry an inline link to a primary source pinned to a tag or commit. Anything marked **[INFERENCE]** is my reasoning about how a fact applies to tgk. Pinned sources:
Linux `v6.12` (torvalds/linux; the text is identical in the gregkh mirror I fetched), XNU `xnu-12377.121.6`, systemd `v257`, sysinfo `v0.40.5` (the GitHub tag is byte-identical to `~/.cargo/registry/.../sysinfo-0.40.5`, which I checked with `diff`), oomd `5ad37c5e`, senpai `c51e8e21`, moby `v27.3.1`.

Local observation on this machine (`uname -r` = `6.18.58.1-microsoft-standard-WSL2`): `/proc/pressure/{cpu,io,memory}` exist and are populated, and `/proc/config.gz` has `CONFIG_PSI=y` with `# CONFIG_PSI_DEFAULT_DISABLED is not set`. This shell's processes sit in cgroup `0::/non-systemd`, so they have no systemd user manager scope. Both facts matter for the fallbacks below.

---

### TL;DR

1. **Utilization is not the problem; saturation is.** Gregg's USE method defines saturation as "the degree to which the resource has extra work which it can't service, often queued" and says "any degree of saturation can be a problem" ([usemethod.html](https://www.brendangregg.com/usemethod.html), "Interpretation" section). Five-minute utilization averages hide 100% bursts; Gregg describes a customer with CPU-saturation latency whose tools "showed CPU utilization was never higher than 80%" ([same page](https://www.brendangregg.com/usemethod.html)). tgk's 60%/90% avg-CPU rule measures the wrong thing.
2. **On Linux, PSI is the right signal.** It reports the share of wall time that tasks were *stalled* on CPU, memory or IO, per system and per cgroup, as 10 s, 60 s and 300 s averages plus a monotonic `total` in µs ([psi.rst L45-L64](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L45-L64)). It is on by default (`CONFIG_PSI_DEFAULT_DISABLED` defaults to `n`) and enabled in the WSL2 kernel config.
3. **On macOS, use the kernel's own memory-pressure level** (`kern.memorystatus_vm_pressure_level` → 1/2/4) plus compressor and swap *rates* from `host_statistics64`. For CPU use the run-queue load average. "Used memory %" is not a contention signal on either OS.
4. **sysinfo has pitfalls specific to tgk's workloads.** Per-process `cpu_usage` stays 0 until a process has been refreshed two or three times, so short-lived compiler and test processes are invisible. Linux "global CPU %" counts steal and guest time as busy. macOS `used_memory` is not `total - available`. Summed RSS double-counts shared pages. Docker container CPU never appears in the run's process tree.
5. **Copy the control patterns from oomd, systemd-oomd and senpai:**
   - compare against a threshold *for a sustained duration*;
   - wait out a post-action delay because "pressure counters are lagging";
   - require corroborating evidence;
   - step asymmetrically: back off fast, probe up slowly and only after a grace period.

   All four are in the cited sources.

---

### 1. Utilization vs saturation (USE method)

**FACT, definitions** ([usemethod.html](https://www.brendangregg.com/usemethod.html), "Terminology"):
- utilization: "the average time that the resource was busy servicing work"
- saturation: "the degree to which the resource has extra work which it can't service, often queued"
- errors: "the count of error events"

**FACT, interpretation** (same page, "Interpretation"):
- "100% utilization is usually a sign of a bottleneck (check saturation and its effect to confirm)".
- "When utilization is measured over a relatively long time period (multiple seconds or minutes), a total utilization of, say, 70% can hide short bursts of 100% utilization."
- On saturation: "any degree of saturation can be a problem (non-zero). This may be measured as the length of a wait queue, or time spent waiting on the queue."
- "A burst of high utilization can cause saturation and performance issues, even though utilization is low when averaged over a long interval." Gregg's example is a monitoring tool "reporting five minute averages, during which CPU utilization hit 100% for seconds at a time."
- CPUs differ from disks: CPUs "can be interrupted ('preempted') at almost any moment", so high CPU utilization alone is less harmful than high disk utilization.

**FACT, saturation metrics per resource, from Gregg's checklists:**
- Linux ([use-linux.html](https://www.brendangregg.com/USEmethod/use-linux.html)):
  - CPU saturation: `vmstat 1` "r" > CPU count, `sar -q` runq-sz > CPU count, and per process "/proc/PID/schedstat 2nd field (sched_info.run_delay)".
  - Memory saturation: `vmstat` "si"/"so" (swapping) and `sar -B` "pgscank + pgscand" (page scanning).
- macOS ([use-macosx.html](https://www.brendangregg.com/USEmethod/use-macosx.html)):
  - CPU saturation: "uptime, 'load averages' > CPU count".
  - Memory saturation: "vm_stat 1, 'pageout'", a high rate of page-ins and page-outs, and "sysctl vm.memory_pressure".
- Gregg's paper is "Thinking Methodically about Performance", ACM Queue 10(12), 2012 ([queue.acm.org/detail.cfm?id=2413037](https://queue.acm.org/detail.cfm?id=2413037)). Cloudflare blocked my fetch, so the quotes above come from his own USE page, which presents the same method.

**[INFERENCE] for tgk:**
- "Average system CPU < 60% over 5 minutes" says nothing about whether runs were queued during their compile bursts.
- "Average CPU > 90%" is not, by itself, a reason to reduce concurrency. A batch build using 100% of the CPUs is using the machine well. It only hurts when the *queueing* it causes slows things that matter: test timeouts, the user's IDE, or memory thrash.
- Suggestions should therefore increase on *demand plus no saturation* and decrease on *sustained saturation*. Utilization thresholds should play at most a secondary role.

---

### 2. Linux PSI (pressure stall information)

#### 2.1 Semantics (kernel docs and source)

- **Files.** `/proc/pressure/{cpu,memory,io}`, each with the format ([psi.rst L39-L44](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L39-L44)):
  `some avg10=0.00 avg60=0.00 avg300=0.00 total=0`
  `full avg10=0.00 avg60=0.00 avg300=0.00 total=0`
- **some / full.** "The 'some' line indicates the share of time in which at least some tasks are stalled on a given resource." "The 'full' line indicates the share of time in which all non-idle tasks are stalled on a given resource simultaneously. In this state actual CPU cycles are going to waste, and a workload that spends extended time in this state is considered to be thrashing." ([psi.rst L45-L56](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L45-L56))
- **CPU full.** "CPU full is undefined at the system level, but has been reported since 5.13, so it is set to zero for backward compatibility." ([psi.rst L57-L58](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L57-L58); introduced by [commit e7fcd762](https://github.com/torvalds/linux/commit/e7fcd762282332f765af2035a9568fb126fa3c01), "psi: Add PSI_CPU_FULL state"). At the cgroup level CPU full *is* meaningful: "FULL means all non-idle tasks in the cgroup are delayed on the CPU resource which is being used by others outside of the cgroup or throttled by the cgroup cpu.max configuration" ([psi.c L46-L50](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L46-L50)). I observed `cpu full ... total=0` at the system level here, consistent with this.
- **What "productive" means per resource.** "For IO, productive means a running task. For memory, productive means a running task that isn't a reclaimer. For CPU, productive means an on-CPU task." ([psi.c L41-L44](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L41-L44)). So CPU "some" is runnable-but-waiting time, the run-queue saturation in USE terms.
- **Multi-CPU normalization, the exact formula** ([psi.c L85-L102](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L85-L102)):
  ```
  threads = min(nr_nonidle_tasks, nr_cpus)
     SOME = min(nr_delayed_tasks / threads, 1)
     FULL = (threads - min(nr_productive_tasks, threads)) / threads
  ```
  The source's examples: 257 CPU-bound tasks on 256 CPUs give CPU SOME = 0.4%, not 100%. With 4 tasks on 4 CPUs and one memory-delayed, SOME = FULL = 25%. Per-CPU times are aggregated as `tSOME = sum(tSOME[i] * tNONIDLE[i]) / tNONIDLE` ([psi.c L117-L133](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L117-L133)).
  **[INFERENCE]** PSI already scales with core count. A one-task overrun on a 28-core box barely registers, which is the behaviour tgk wants.
- **Averaging.** `PSI_FREQ (2*HZ+1) /* 2 sec intervals */`, `EXP_10s 1677 /* 1/exp(2s/10s) */`, `EXP_60s 1981`, `EXP_300s 2034` ([psi.c L157-L160](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L157-L160)). `calc_avgs()` computes `pct = time*100/period` per 2 s period and applies the `calc_load` EWMA with those constants. Periods with no activity decay towards 0 ([psi.c L320-L338](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L320-L338)). The `total` field is cumulative stall time in µs, exported "to allow detection of latency spikes which wouldn't necessarily make a dent in the time averages, or to average trends over custom time frames" ([psi.rst L60-L65](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L60-L65)).
  **[INFERENCE]** tgk can diff `total` between its own 2 s samples to get exact stall-µs over any window, such as a run's lifetime. It does not have to trust the EWMAs.

#### 2.2 Triggers (poll-based thresholds)

- **Format and window.** Write `<some|full> <stall amount in us> <time window in us>`; for example `some 150000 1000000` means 150 ms of stall in any 1 s window. Then poll for `POLLPRI` ([psi.rst L70-L93](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L70-L93)). Each trigger needs its own fd.
- **Window limits.** "The kernel accepts window sizes ranging from 500ms to 10s". While stalled, growth is checked "10 times per tracking window" ([psi.rst L98-L106](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L98-L106)). Notifications are rate-limited to one per window, and a monitor stays active for at least one window ([psi.rst L112-L116](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L112-L116)). Constants: `WINDOW_MAX_US 10000000`, `UPDATES_PER_WINDOW 10` ([psi.c L163-L164](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L163-L164)).
- **Unprivileged use.** "Unprivileged users can also create monitors, with the only limitation that the window size must be a multiple of 2s" ([psi.rst L108-L110](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L108-L110)). The kernel decides privilege with `cap_raised(file->f_cred->cap_effective, CAP_SYS_RESOURCE)` ([psi.c L1296](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L1296)). Unprivileged triggers were added by [commit d82caa27](https://github.com/torvalds/linux/commit/d82caa273565b45fcf103148950549af76c314b0) (dated 2023-03-30; [INFERENCE] Linux 6.5). Triggers themselves came from [commit 0e94682b](https://github.com/torvalds/linux/commit/0e94682b73bfa6c44c98af7a26771c9c08c055d5) "psi: introduce psi monitor" (2019-05; [INFERENCE] 5.2).
- **[INFERENCE]** tgk samples every 2 s anyway. Plain reads of `avg10` and `total` are enough; triggers only add value for sub-second reaction, which suggestion-making does not need. Unprivileged triggers also do not exist before ~6.5.

#### 2.3 cgroup v2 per-cgroup pressure

- "Each subdirectory in the cgroupfs mountpoint contains cpu.pressure, memory.pressure, and io.pressure files; the format is the same as the /proc/pressure/ files. Per-cgroup psi monitors can be specified and used the same way as system-wide ones." ([psi.rst L178-L189](https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst?plain=1#L178-L189))
- Writing `0` to `cgroup.pressure` disables PSI accounting for that cgroup; the default is `1` ([cgroup-v2.rst L1035-L1050](https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst?plain=1#L1035-L1050)).
- Related per-cgroup files:
  - `cpu.stat`: "always reports" `usage_usec`, `user_usec`, `system_usec` whether or not the controller is enabled ([cgroup-v2.rst L1094-L1110](https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst?plain=1#L1094-L1110)).
  - `memory.current`: "total amount of memory currently being used by the cgroup and its descendants" ([L1226-L1231](https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst?plain=1#L1226-L1231)).
  - `memory.peak`: "max memory usage recorded for the cgroup and its descendants since either the creation of the cgroup or the most recent reset for that FD" ([L1345-L1353](https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst?plain=1#L1345-L1353)).
  - `memory.stat` keys `anon`, `file`, `workingset_refault_anon|file` and `pgmajfault` ([L1423-L1584](https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst?plain=1#L1423-L1584)).
- **Delegation.** A non-root process can move a PID into a cgroup only if it can write that cgroup's `cgroup.procs` *and* the `cgroup.procs` of the common ancestor of source and destination ([cgroup-v2.rst L556-L574](https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst?plain=1#L556-L574)). systemd's `user@.service` sets `Delegate=pids memory cpu` and `DelegateSubgroup=init.scope` ([units/user@.service.in L28-L29](https://github.com/systemd/systemd/blob/v257/units/user%40.service.in#L28-L29)). Scope units "manage externally created processes"; `systemd-run --scope` creates one from the command line, and the processes "remain children of the original process that forked them off" ([systemd.scope(5) source](https://github.com/systemd/systemd/blob/v257/man/systemd.scope.xml)).
  **[INFERENCE]** `systemd-run --user --scope -- <cmd>`, or the equivalent `StartTransientUnit` D-Bus call with the child's PID, gives each tgk run its own cgroup with `cpu.stat`, `memory.peak` and per-run `cpu/memory/io.pressure`, and tgk stays the parent that reaps the exit status.

#### 2.4 Availability

- PSI was merged by [commit eb414681](https://github.com/torvalds/linux/commit/eb414681d5a07d28d2ff90dc05f69ec6b232ebd2) (2018-10-26; [INFERENCE] Linux 4.20). senpai's code comments "Ensure psi is available in Linux 4.20+" ([senpai.py L39](https://github.com/facebookincubator/senpai/blob/c51e8e21de5c459406a015c1860d5f6c5ff6a426/senpai.py#L39)).
- Kconfig: `config PSI` "Say N if unsure". `PSI_DEFAULT_DISABLED` defaults to `n`; if a distro sets it to `y`, tracking is off "but can be enabled through passing psi=1 on the kernel commandline" ([init/Kconfig L653-L691](https://github.com/torvalds/linux/blob/v6.12/init/Kconfig#L653-L691)). The boot parameter parsing is `__setup("psi=", setup_psi)` ([psi.c L145-L154](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c#L145-L154)). If the kernel lacks PSI or has it disabled, the `/proc/pressure/*` files are missing or unreadable, so tgk must probe for them and fall back.
- WSL2: Microsoft's kernel config has `CONFIG_PSI=y` and `# CONFIG_PSI_DEFAULT_DISABLED is not set` ([config-wsl L151-L152, branch linux-msft-wsl-6.18.y @973583ff](https://github.com/microsoft/WSL2-Linux-Kernel/blob/973583ffa754d182305783311dfd0635c68f53a5/arch/x86/configs/config-wsl#L151-L152)), and I observed it live on this host. The same config has `CONFIG_SCHED_INFO=y` (so `/proc/<pid>/schedstat` works) and `CONFIG_MEMCG=y`.
- WSL2 caveat: all WSL distros share one VM. Docker Desktop's WSL 2 engine "runs in the same WSL 2 VM as your other WSL distributions, so they share one set of memory and CPU limits from your `.wslconfig`" ([Docker VMM docs](https://docs.docker.com/desktop/features/vmm/)). The VM defaults to "50% of total memory on Windows" and swap of "25% of memory size on Windows" ([wsl-config.md L237-L242 @f44fcd3a](https://github.com/MicrosoftDocs/WSL/blob/f44fcd3a5456937ac8796e1091e22e2608c9f901/WSL/wsl-config.md?plain=1#L237-L242)).
  **[INFERENCE]** Inside WSL2, PSI sees pressure inside the VM, including Docker-in-WSL containers, but cannot see Windows-host pressure. MemTotal is the VM's cap, not the laptop's RAM.

#### 2.5 How the production PSI consumers decide (exact algorithms)

**systemd-oomd (v257)**
- Constants ([oomd-manager.h L12-L28](https://github.com/systemd/systemd/blob/v257/src/oom/oomd-manager.h#L12-L28)): `SWAP_INTERVAL_USEC 150000`, `MEM_PRESSURE_INTERVAL_USEC (1 * USEC_PER_SEC)`, `DEFAULT_MEM_PRESSURE_DURATION_USEC (30 * USEC_PER_SEC)`, `DEFAULT_MEM_PRESSURE_LIMIT_PERCENT 60`, `DEFAULT_SWAP_USED_LIMIT_PERCENT 90`, `THRESHOLD_SWAP_USED_PERCENT 5`, `RECLAIM_DURATION_USEC (30 * USEC_PER_SEC)`, `POST_ACTION_DELAY_USEC (15 * USEC_PER_SEC)`.
- It reads the **full** line of the cgroup's `memory.pressure`: `read_resource_pressure(p, PRESSURE_TYPE_FULL, ...)` ([oomd-util.c L424](https://github.com/systemd/systemd/blob/v257/src/oom/oomd-util.c#L424)).
- Detection, in `oomd_pressure_above` ([oomd-util.c L72-L109](https://github.com/systemd/systemd/blob/v257/src/oom/oomd-util.c#L72-L109)): if `avg10 > limit`, record `hit_start` on the first hit. The cgroup becomes a target once `now - hit_start >= duration`. Any sample at or below the limit resets `hit_start = 0`.
- Action guards ([oomd-manager.c L478-L506](https://github.com/systemd/systemd/blob/v257/src/oom/oomd-manager.c#L478-L506)):
  - "Since pressure counters are lagging, we need to wait a bit after a kill to ensure we don't read stale values and go on a kill storm" (the 15 s post-action delay).
  - Skip the target unless there was reclaim activity in the last 30 s, because otherwise killing "won't help anyways".
  - Kill only one cgroup per iteration.
- Documentation ([oomd.conf.xml](https://github.com/systemd/systemd/blob/v257/man/oomd.conf.xml)): `DefaultMemoryPressureLimit=` "Defaults to 60%" and "represents the fraction of time in a 10 second window in which all tasks in the control group were delayed". `DefaultMemoryPressureDurationSec=` "Defaults to 30 seconds when unset or 0". `SwapUsedLimit=` "Defaults to 90%".

**Meta oomd (5ad37c5e)**
- Desktop config ([etc/desktop.json L33-L60](https://github.com/facebookincubator/oomd/blob/5ad37c5ef1c85dc8ab9136dd4b2720e54bc3e019/src/oomd/etc/desktop.json#L33-L60)): "user pressure above 60 for 30s" on `user.slice`, and "system pressure above 80 for 60s" on `system.slice`. Each is ANDed with `memory_reclaim` over 10 s. A separate rule fires on "free swap goes below 10 percent" ([L84](https://github.com/facebookincubator/oomd/blob/5ad37c5ef1c85dc8ab9136dd4b2720e54bc3e019/src/oomd/etc/desktop.json#L84)).
- `pressure_above`: "CONTINUE if the 10s `pressure_type` pressure > `threshold` longer than `duration`". `pressure_type` defaults to `full` ([docs/core_plugins.md L101-L126](https://github.com/facebookincubator/oomd/blob/5ad37c5ef1c85dc8ab9136dd4b2720e54bc3e019/docs/core_plugins.md#L101-L126)).
- `pressure_rising_beyond`: "CONTINUE if 1m pressure > threshold for longer than duration && trending above threshold (10s > threshold) && 10s not falling rapidly" ([core_plugins.md L60-L63](https://github.com/facebookincubator/oomd/blob/5ad37c5ef1c85dc8ab9136dd4b2720e54bc3e019/docs/core_plugins.md#L60-L63)). "Falling rapidly" means `sec_10 < last.sec_10 * fast_fall_ratio_`, with default `fast_fall_ratio_{0.85}` ([PressureRisingBeyond.cpp L93-L116](https://github.com/facebookincubator/oomd/blob/5ad37c5ef1c85dc8ab9136dd4b2720e54bc3e019/src/oomd/plugins/PressureRisingBeyond.cpp#L93-L116), [.h L48](https://github.com/facebookincubator/oomd/blob/5ad37c5ef1c85dc8ab9136dd4b2720e54bc3e019/src/oomd/plugins/PressureRisingBeyond.h#L48)).

**senpai (Meta, c51e8e21): a PSI-driven feedback controller**
- Defaults ([senpai.py L173-L180](https://github.com/facebookincubator/senpai/blob/c51e8e21de5c459406a015c1860d5f6c5ff6a426/senpai.py#L173-L180)): `--interval 6`, `--pressure 10*1000` (µs), `--max-probe 0.01`, `--max-backoff 1.0`, `--coeff-probe 10`, `--coeff-backoff 20`.
- Loop ([senpai.py L113-L153](https://github.com/facebookincubator/senpai/blob/c51e8e21de5c459406a015c1860d5f6c5ff6a426/senpai.py#L113-L153)): every 1 s, `delta = some.total - last_total` and `integral += delta`.
  - If `integral > pressure`: `err = integral/pressure`, `adj = min((err/coeff_backoff)**2 * max_backoff, max_backoff)`. Loosen the limit by `adj` *immediately*, then set `grace_ticks = interval-1`.
  - Otherwise wait out the grace ticks, then tighten by `min((pressure/max(integral,1)/coeff_probe)**2 * max_probe, max_probe)`.
  - `adjust()` resets `integral = 0`.
  - The argparse description says it "targets cumulative memory delays of PRESSURE microseconds over the sampling period of INTERVAL seconds", which works out to 10 ms per 6 s ≈ 0.17% of wall time.
- **[INFERENCE]** This is the asymmetry tgk lacks: a small, slow, grace-gated step towards more aggressive use (max 1% per probe), and a large, immediate step back (up to 100%) when stall time crosses the target. It acts on the *integral of PSI total*, not on utilization.

**[INFERENCE]** The 60%/30 s (systemd-oomd) and 60–80%/30–60 s (oomd) thresholds are **kill** thresholds for imminent OOM. They are far too high for "stop adding concurrency". senpai's ~0.17% "some" target is what "workload barely notices memory pressure" looks like. tgk's thresholds belong between the two, closer to senpai.

---

### 3. Linux memory and CPU-saturation signals besides PSI

#### 3.1 MemAvailable vs "used"
- **Why MemAvailable exists.** Rik van Riel's commit message: programs estimating free memory "generally do this by adding up 'free' and 'cached', which was fine ten years ago, but is pretty much guaranteed to be wrong today. It is wrong because Cached includes memory that is not freeable as page cache, for example shared memory segments, tmpfs, and ramfs, and it does not include reclaimable slab memory" ([commit 34e431b0](https://github.com/torvalds/linux/commit/34e431b0ae398fc54ea69ff85ec700722c9da773), Jan 2014; [INFERENCE] 3.14).
- **Documented meaning.** "An estimate of how much memory is available for starting new applications, without swapping. Calculated from MemFree, SReclaimable, the size of the file LRU lists, and the low watermarks in each zone." ([proc.rst L1076-L1084](https://github.com/torvalds/linux/blob/v6.12/Documentation/filesystems/proc.rst?plain=1#L1076-L1084))
- **Exact formula** (`si_mem_available`, [mm/show_mem.c L32-L72](https://github.com/torvalds/linux/blob/v6.12/mm/show_mem.c#L32-L72)):
  ```
  available  = NR_FREE_PAGES - totalreserve_pages
  pagecache  = active_file + inactive_file;  pagecache -= min(pagecache/2, wmark_low);  available += pagecache
  reclaimable = SReclaimable + KReclaimable_misc; reclaimable -= min(reclaimable/2, wmark_low); available += reclaimable
  ```
- **[INFERENCE]** On Linux, sysinfo's `used_memory = MemTotal - MemAvailable` (§5). That avoids the "page cache makes used% look full" trap. It is still a *capacity utilization* number, though: 85% used with zero reclaim stalls is healthy, and 70% used during a fork bomb of anonymous allocations can thrash. Use it for "does another run's peak fit?" headroom, never as a contention trigger.

#### 3.2 Swap: level vs rate
- **[INFERENCE]**
  - `SwapTotal - SwapFree` (what tgk's "swap grew > 64 MiB" rule uses) is a *level*. Linux does not proactively swap pages back in, so the level ratchets up and stays high after a transient event. It also grows when cold, idle anonymous pages are pushed out, which is harmless.
  - The saturation signal is the *rate* of page movement, especially swap-**in**: a task blocked waiting for its page. That matches Gregg's memory-saturation metric "vmstat 1, si/so (swapping)" ([use-linux.html](https://www.brendangregg.com/USEmethod/use-linux.html)). Swap-in time also shows up directly in PSI memory stalls.
- **Counters in `/proc/vmstat`** (all cumulative; I read them on this host): `pswpin`, `pswpout`, `pgmajfault`, `pgscan_kswapd`, `pgscan_direct`, `pgsteal_direct`, `allocstall_normal`, `workingset_refault_anon`, `workingset_refault_file`.
  - Per cgroup, `memory.stat` exposes `workingset_refault_*` and `pgmajfault` ([cgroup-v2.rst L1533-L1584](https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst?plain=1#L1533-L1584)).
  - Docker's docs: "'Major' faults happen when the kernel needs to read data from disk" ([runmetrics](https://docs.docker.com/engine/containers/runmetrics/)).
  - **[INFERENCE]** `pgscan_direct`, `allocstall_*` (direct reclaim) and `workingset_refault_*` (re-reading recently evicted pages, i.e. thrash) are the best non-PSI fallback. Major faults also include normal file reads at program start, so they are noisy for builds.

#### 3.3 Load average and run-queue counts on Linux
- "The global load average is an exponentially decaying average of nr_running + nr_uninterruptible." ([kernel/sched/loadavg.c L16-L25](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/loadavg.c#L16-L25)). Constants: `LOAD_FREQ (5*HZ+1) /* 5 sec intervals */`, `EXP_1 1884`, `EXP_5 2014`, `EXP_15 2037` ([include/linux/sched/loadavg.h L20-L23](https://github.com/torvalds/linux/blob/v6.12/include/linux/sched/loadavg.h#L20-L23)).
  **[INFERENCE]** Linux load includes D-state (uninterruptible, usually I/O or lock) tasks. Load > nCPU on Linux can mean disk or NFS waits, not CPU queueing. Docker overlayfs and image extraction can inflate it. Don't use it as a CPU signal on Linux when PSI is available.
- `/proc/stat`: "procs_running ... total number of threads that are running or ready to run" and "procs_blocked ... currently blocked, waiting for I/O" ([proc.rst L1568-L1572](https://github.com/torvalds/linux/blob/v6.12/Documentation/filesystems/proc.rst?plain=1#L1568-L1572)). These are instantaneous gauges, so they are noisy at 2 s sampling.
- Per-task CPU wait: `/proc/<pid>/schedstat` fields are "1) time spent on the cpu (in nanoseconds) 2) time spent waiting on a runqueue (in nanoseconds) 3) # of timeslices run" ([sched-stats.rst L157-L165](https://github.com/torvalds/linux/blob/v6.12/Documentation/scheduler/sched-stats.rst?plain=1#L157-L165)). It needs `CONFIG_SCHED_INFO`, which is on in WSL2 (above).
  **[INFERENCE]** Summing field 2 over a run's process tree gives per-run "time spent queued for CPU" without cgroups, but processes that exit between samples are lost.
- **CPU utilization semantics.** `/proc/<pid>/stat` `utime` "includes guest time". `cutime`/`cstime` are "this process's waited-for children" ([proc_pid_stat(5)](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html), fields 14-17).
  **[INFERENCE]** For `make`/`cargo`/`npm` trees, the root's `cutime + cstime` accumulates CPU of every already-reaped descendant (each intermediate parent waits on its children). Reading just the root's four fields gives near-complete cumulative CPU for the run, including the short-lived compiler processes that sysinfo misses (§5). Exceptions are double-forked daemons and Docker containers.

---

### 4. macOS

#### 4.1 Memory pressure: what the kernel itself uses
- **Levels** ([xnu doc/vm/memorystatus_notify.md L24-L37](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/doc/vm/memorystatus_notify.md?plain=1#L24-L37)): internal levels `Normal 0`, `Warning 1` ("beginning to experience memory pressure"), `Urgent 2` ("Synonymous with Warning"), `Critical 3` ("Expect latencies"), and `Jetsam 4` (kernel-only).
- **Sysctl values.** `kern.memorystatus_vm_pressure_level` returns the *dispatch* level via `convert_internal_pressure_level_to_dispatch_level()`: Normal→`NOTE_MEMORYSTATUS_PRESSURE_NORMAL`, Warning/Urgent→`..._WARN`, Critical→`..._CRITICAL` ([kern_memorystatus_notify.c L1776-L1806](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_memorystatus_notify.c#L1776-L1806)). Those constants are `0x00000001`, `0x00000002` and `0x00000004` ([bsd/sys/event_private.h L301-L303](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/sys/event_private.h#L301-L303)). **So the sysctl reads 1, 2 or 4.**
- **Access.** The sysctl handler calls `priv_check_cred(... PRIV_VM_PRESSURE ...)` only under `#if !XNU_TARGET_OS_OSX`, so on macOS any user can read it. On release kernels it is registered `CTLFLAG_RD | CTLFLAG_MASKED`, which hides it from `sysctl -a` but leaves it readable by name ([kern_memorystatus_notify.c L1884-L1910](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_memorystatus_notify.c#L1884-L1910)). Apple's own `memory_pressure` tool reads exactly `read_sysctl_int("kern.memorystatus_vm_pressure_level")` ([system_cmds memory_pressure.c L380](https://github.com/apple-oss-distributions/system_cmds/blob/system_cmds-1042.120.1/memory_pressure/memory_pressure.c#L380)).
- **Thresholds and hysteresis** ([memorystatus_notify.md L39-L71](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/doc/vm/memorystatus_notify.md?plain=1#L39-L71)):
  - `AVAILABLE_NON_COMPRESSED_MEMORY = (active + inactive + free + speculative)`.
  - Warning rises when that drops below `VM_PAGE_COMPRESSOR_COMPACT_THRESHOLD` (macOS: `0.5 * AVAILABLE_MEMORY`) and falls back at `1.2 ×` that.
  - Critical rises at `1.2 * VM_PAGE_COMPRESSOR_SWAP_UNTHROTTLE_THRESHOLD` (macOS: `0.29 * AVAILABLE_MEMORY`) and falls back at `1.4 ×`.
  - The code is `VM_PRESSURE_NORMAL_TO_WARNING` etc. ([osfmk/vm/vm_pageout.c L10750-L10811](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/vm/vm_pageout.c#L10750-L10811)). The doc's design note: "If overall memory demand is such that, even with compression, the working set no longer fits in available memory, then the system begins making room by notifying processes, dropping caches, defragmenting the compressor pool, and swapping to disk" ([L97-L103](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/doc/vm/memorystatus_notify.md?plain=1#L97-L103)).
  - **[INFERENCE]** The level already carries kernel-side hysteresis (1.2× and 1.4× bands), so it is a stable input. Warning (2) means the working set no longer fits uncompressed.
- **Free percentage.** `memorystatus_level = (available_memory * 100) / total_pages`, where `available_memory` is `memorystatus_get_available_page_count()` ([vm_pageout.c L5262-L5283](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/vm/vm_pageout.c#L5262-L5283)). It is exported as `SYSCTL_INT(_kern, OID_AUTO, memorystatus_level, CTLFLAG_RD ...)` ([kern_memorystatus.c L891](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_memorystatus.c#L891)) and printed by `memory_pressure` as "System-wide memory free percentage" ([memory_pressure.c L129-L140, L686](https://github.com/apple-oss-distributions/system_cmds/blob/system_cmds-1042.120.1/memory_pressure/memory_pressure.c#L129-L140)).
- **Push notifications.** A dispatch source of type `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE` with mask `DISPATCH_MEMORYPRESSURE_NORMAL|WARN|CRITICAL` ([memorystatus_notify.md L5-L9, L29-L35](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/doc/vm/memorystatus_notify.md?plain=1#L5-L35); Apple: "A dispatch source that monitors the memory pressure of the system. The handle is unused and you should pass 0" ([developer.apple.com](https://developer.apple.com/documentation/dispatch/dispatch_source_type_memorypressure))).
- **Apple user-facing semantics.** "Memory pressure is determined by the amount of free memory, swap rate, wired memory, and file cached memory" ([Activity Monitor guide](https://support.apple.com/guide/activity-monitor/view-memory-usage-actmntr1004/mac)). "When you have free or unused memory, your computer performance does not necessarily improve... Yellow memory pressure: Your computer might eventually need more RAM. Red memory pressure: Your computer needs more RAM" ([check if your Mac needs more RAM](https://support.apple.com/guide/activity-monitor/check-if-your-mac-needs-more-ram-actmntr34865/mac)).

#### 4.2 Compressor and swap counters (`host_statistics64(HOST_VM_INFO64)`)
- `struct vm_statistics64` ([osfmk/mach/vm_statistics.h L142-L176](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/mach/vm_statistics.h#L142-L176)) contains the following.
  - Gauges: `free_count`, `active_count`, `inactive_count`, `wire_count`, `purgeable_count`, `speculative_count` ("already accounted for in free_count"), `compressor_page_count` ("pages used by the compressed pager"), `external_page_count` ("file-backed"), `internal_page_count` ("anonymous"), `total_uncompressed_pages_in_compressor`, `swapped_count`.
  - Lifetime counters: `pageins`, `pageouts`, `faults`, `decompressions`, `compressions`, `swapins` ("swapped in via compressor segments"), `swapouts`.
- **Rate limiting.** For non-platform binaries the kernel serves at most 2–10 requests (a random number) per 1 s window per flavor and answers the rest from a cache (`HOST_STATISTICS_TIME_WINDOW 1`, `HOST_STATISTICS_MAX_REQUESTS 10`, `HOST_STATISTICS_MIN_REQUESTS 2`; [osfmk/kern/host.c L586-L588, L769-L800](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/host.c#L769-L800)). **[INFERENCE]** One call per flavor every 2 s is fine. The cache is global, so other pollers can occasionally hand tgk a stale snapshot. Use counter deltas over ≥10 s.
- **Why "used memory" misleads on macOS.** **[INFERENCE, from the above]** macOS deliberately keeps RAM full of file cache (`external`/`inactive`), and compresses anonymous memory before swapping. "Used" can sit at 90%+ with Normal pressure. Conversely, heavy `decompressions`/`swapins` rates mean pages are being faulted back, the macOS analogue of Linux memory "some" stall, even when "used %" looks flat. Gregg's macOS checklist likewise puts memory saturation in "pageout" and "frequent anonpgin == pain" ([use-macosx.html](https://www.brendangregg.com/USEmethod/use-macosx.html)).

#### 4.3 CPU saturation on macOS
- **BSD load average** (`vm.loadavg`, `getloadavg`): `compute_averunnable` runs every 5 s on `sched_nrun` with `cexp = exp(-1/12), exp(-1/60), exp(-1/180)`, giving "averages over 1, 5, and 15 minutes when sampling at 5 second intervals" ([bsd/kern/kern_synch.c L455-L477](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_synch.c#L455-L477); sysctl at [kern_sysctl.c L3819-L3835](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_sysctl.c#L3819-L3835); 5 s period at [sched_average.c L112](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/sched_average.c#L112)).
- **What is counted.** `sched_nrun = nthreads` where `nthreads = sched_run_buckets[TH_BUCKET_RUN] - 1`, i.e. runnable threads only ([sched_average.c L286-L306](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/sched_average.c#L286-L306)). **[INFERENCE]** Unlike Linux, macOS load excludes I/O-blocked threads. On macOS, `load / ncpu > 1` really is run-queue (CPU) saturation, which makes it the best available CPU saturation signal there.
- **Mach load averages with a 5 s horizon.** `host_statistics(HOST_LOAD_INFO)` copies `avenrun[3]` and `mach_factor[3]`, "scaled by LOAD_SCALE" (`LOAD_SCALE 1000`) ([host.c L437-L451](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/host.c#L437-L451), [host_info.h L229-L232](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/mach/host_info.h#L229-L232), [processor_info.h L126](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/mach/processor_info.h#L126)). The decay constants are `frac(5)`, `frac(30)`, `frac(60)`, i.e. 5 s, 30 s and 1 min averages over the same runnable count ([sched_average.c L90-L94, L332-L341](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/sched_average.c#L90-L94)).
  `mach_factor` = `(ncpus - nthreads)` when under-committed, else `ncpus/(nthreads+1)` ([L315-L319](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/sched_average.c#L315-L319)), a direct "spare CPUs" measure.
- **Heterogeneous cores.** `hw.nperflevels` "Number of performance levels supported by this system" ([bsd/kern/kern_mib.c L1017](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_mib.c#L1017)). **[INFERENCE]** On Apple Silicon a fully busy efficiency core counts the same as a performance core in sysinfo's averaged CPU% (§5) and in `ncpu`. Normalizing load by `hw.perflevel0.logicalcpu` (P-cores) is more honest for CPU-heavy builds.

---

### 5. `sysinfo` 0.40.5: exactly what tgk measures today

tgk's sampler calls `refresh_cpu_usage()` and `refresh_memory()`, records `global_cpu_usage()`, `used_memory()/total_memory()` and `used_swap()`, and sums `cpu_usage()` and `memory()` over the run's process tree, refreshing **all** processes every 2 s (`src/server/sampler.rs`).

#### Linux
| API | Computation (cited) | Pitfall [INFERENCE unless noted] |
|---|---|---|
| `used_memory` | `mem_total - mem_available`, read from `/proc/meminfo` `MemAvailable`. Fallback for kernels < 3.14: `free + buffers + cached + sreclaimable - shmem` ([linux/system.rs L194-L230, L294-L296](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/system.rs#L194-L230)) | Correct for capacity; not a contention signal (§3.1). |
| `available_memory` | `MemAvailable` ([L290-L292](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/system.rs#L290-L292)) | Best Linux headroom number. |
| `used_swap` | `SwapTotal - SwapFree` ([L307-L309](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/system.rs#L307-L309)) | A ratcheting level, not a rate (§3.2). |
| `global_cpu_usage` | Diff of `/proc/stat` jiffies. `percent = (Δnice + Δuser + Δsystem(=system+irq+softirq) + Δsteal + Δguest) / Δtotal × 100`, capped at 100. `idle + iowait` count as idle. guest is subtracted from user/nice first ([linux/cpu.rs L237-L240, L252-L281, L318-L367](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/cpu.rs#L318-L367)) | **Steal counts as busy.** In WSL2 or cloud VMs, host contention inflates "CPU %". Not refreshed if called within `MINIMUM_CPU_UPDATE_INTERVAL = 200ms` ([system.rs L74](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/system.rs#L74); [cpu.rs L45-L60](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/cpu.rs#L45-L60)). |
| process `cpu_usage` | `(Δutime + Δstime) / (Δglobal_total_jiffies / ncpus) × 100`, capped at `ncpus × 100` ([system.rs L146-L169](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/system.rs#L146-L169)). **Returns early, leaving 0, while `old_utime == 0 && old_stime == 0`** ([process.rs L757-L779](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/process.rs#L757-L779)). The docs say a process "needs to be refreshed **twice**" ([common/system.rs L2040-L2055](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/common/system.rs#L2040-L2055)) | **Scale: 100 = one core; the maximum is ncpu×100** (FACT, the same doc: "might be bigger than 100 if run on a multi-core machine"). At 2 s sampling, a process first seen with 0 ticks needs a **third** refresh. Processes living less than about 2–4 s (rustc, cc, jest workers, short test binaries) contribute **zero**. Their CPU is only recoverable via the parent's `cutime` (§3.3) or a cgroup's `usage_usec`. Children are not included (only `utime/stime`, [process.rs L1373](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/process.rs#L1373)). |
| process `memory` | `statm` field 2 (resident) × page size ([process.rs L1333-L1352](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/process.rs#L1333-L1352)) | Resident = `VmRSS = RssAnon + RssFile + RssShmem` ([proc.rst L266-L270](https://github.com/torvalds/linux/blob/v6.12/Documentation/filesystems/proc.rst?plain=1#L266-L270)). Summing over a tree **double-counts shared libraries and shared memory** (Chrome/Electron multi-process tests especially), so per-run memory is overestimated. |

#### macOS
| API | Computation (cited) | Pitfall [INFERENCE unless noted] |
|---|---|---|
| `available_memory` | `(active + inactive + free) × page` ([apple/system.rs L192-L199](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/system.rs#L192-L199)) | Includes *active* pages, so it is not "free for new work". It mirrors XNU's AVAILABLE_NON_COMPRESSED. |
| `used_memory` | `(internal - purgeable + wire + compressor_page_count) × page` ([L200-L204](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/system.rs#L200-L204), [L359-L361](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/system.rs#L359-L361)) | `used + available ≠ total` (FACT by the formulas). tgk's `used/total %` on macOS means "anon + wired + compressed", roughly Activity Monitor's "Memory Used" minus cached files. That is a different quantity from Linux's, so **the same 70%/85% thresholds mean different things per OS.** |
| `used_swap` | `xsw_usage.xsu_total - xsu_avail` from `vm.swapusage` ([L155-L171, L372-L374](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/system.rs#L155-L171)) | macOS swap files grow and shrink dynamically; still a level, not a rate. |
| `global_cpu_usage` | Per core `(Δuser + Δsystem + Δnice) / (Δin_use + Δidle) × 100` from `host_processor_info(PROCESSOR_CPU_LOAD_INFO)`, then an **unweighted mean over cores** ([apple/cpu.rs L228-L268, L271-L300](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/cpu.rs#L228-L300)). The first call only initializes ([L31-L42](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/cpu.rs#L31-L42)) | E-cores and P-cores are weighted equally (§4.3). |
| process `cpu_usage` | `Δ(pti_total_user + pti_total_system) / time_interval × 100`. `time_interval` is the summed tick delta of all cores divided by `cpu_count`, converted to ns, with a floor of 200 ms ([macos/process.rs L331-L381](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/macos/process.rs#L331-L381); [macos/system.rs L113-L154](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/macos/system.rs#L113-L154)). Skipped while the previous total is 0 | The same short-lived-process blind spot. Scale is 100 per core. |
| process `memory` | `pti_resident_size` from `proc_pidinfo(PROC_PIDTASKINFO)` ([macos/process.rs L493, L842](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/macos/process.rs#L842)) | Resident size includes shared pages, and compressed pages are not resident, so it under-reports compressed apps. XNU exposes `ri_phys_footprint` in `rusage_info_v2` ([bsd/sys/resource.h L244-L259](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/sys/resource.h#L244-L259)). |

**Further [INFERENCE] about tgk's sampler:**
- `refresh_processes_specifics(ProcessesToUpdate::All, …)` reads `/proc/<pid>/stat` and `statm` for *every* process on the box every 2 s just to walk one tree. That is the dominant sampling cost. Reading only the run roots' descendants, via `/proc/<pid>/task/*/children` or cgroups, would avoid it.
- The client spawns the command (`src/run.rs`), so after `wait()`, `getrusage(RUSAGE_CHILDREN)` in the client gives exact total CPU seconds and `ru_maxrss` for the whole reaped tree at zero sampling cost. Units of `ru_maxrss` differ: KiB on Linux, bytes on macOS. That claim comes from the getrusage(2) man pages on each OS, which I did not re-fetch here. Verify before relying on it.
- macOS `rusage_info_v2` also has `ri_child_user_time` and `ri_child_system_time` ([resource.h L254-L255](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/sys/resource.h#L254-L255)), readable for another pid via `proc_pid_rusage`.

---

### 6. Docker: what is and is not observable

#### Linux, native Docker Engine
- Container cgroup paths ([Docker runmetrics](https://docs.docker.com/engine/containers/runmetrics/)): "`/sys/fs/cgroup/docker/<longid>/` on cgroup v2, `cgroupfs` driver" and "`/sys/fs/cgroup/system.slice/docker-<longid>.scope/` on cgroup v2, `systemd` driver". "The default cgroup driver ... is `systemd` on v2, `cgroupfs` on v1." For v2 the docs say to read the controller files (`memory.*`, `cpu.*`, `io.*`) per the kernel cgroup-v2 docs.
- **[INFERENCE]** Container processes are started by dockerd, containerd and the shim, not by the `docker run` client. They are **not descendants** of the tgk run's root PID, so tgk's process-tree CPU and RSS miss them entirely. Verify with `ps -ef --forest`. Their load shows up only in system totals: `/proc/stat`, `/proc/pressure/*`, MemAvailable.
- Per-container data is readable from `<cgroup>/cpu.stat usage_usec`, `memory.current`, `memory.peak`, and `cpu|memory|io.pressure` (§2.3).
- Attribution options:
  - Sum all `docker-*.scope` (or `docker/*`) cgroups as one "docker" bucket and apportion it to groups that were running during the interval.
  - Map container to run via Docker events or labels (for example, ask users to pass `--label tgk.run=$TGK_RUN_ID`, if tgk exports such an env var).
  - The Engine API `GET /containers/{id}/stats?stream=false&one-shot=true` gives CPU via `cpu_delta / system_cpu_delta * number_cpus * 100.0` and `used_memory = memory_stats.usage - memory_stats.stats.cache` ([moby api/swagger.yaml L7687-L7716, L7833-L7847](https://github.com/moby/moby/blob/v27.3.1/api/swagger.yaml#L7687-L7716)).
- Rootless Docker places containers under the user's own systemd tree. **[INFERENCE]** Not verified here.

#### Docker Desktop (macOS, Linux and Windows): containers live in a VM
- macOS: "Current versions of Docker Desktop use the Apple Virtualization framework by default" ([Mac FAQ](https://docs.docker.com/desktop/troubleshoot-and-support/faqs/macfaqs/)). Docker VMM is an option on Apple silicon ([VMM docs](https://docs.docker.com/desktop/features/vmm/)).
- Linux: "Docker Desktop on Linux runs a Virtual Machine (VM)" ([Linux install](https://docs.docker.com/desktop/setup/install/linux/)), and "QEMU is the default VMM on Linux" ([VMM docs](https://docs.docker.com/desktop/features/vmm/)).
- Resources: "CPU limit: Specify the maximum number of CPUs to be used by Docker Desktop", "Memory limit: RAM allocated to the Docker VM ... Defaults to 50% of your host's memory", "Swap ... 1 GB default" ([Desktop settings](https://docs.docker.com/desktop/settings-and-maintenance/settings/)). "Docker VMM returns idle memory to the host when containers aren't active" ([VMM docs](https://docs.docker.com/desktop/features/vmm/)).
- **[INFERENCE]**
  - On macOS all container CPU appears as one VM host process. Apple's Virtualization framework runs it in an XPC service process; check the exact process name locally with `ps`, because I could not find it in a primary doc.
  - The host sees VM RSS that grows towards the memory limit and may not shrink, except with Docker VMM. Host "used memory" therefore reflects the VM allocation, not live container demand.
  - Inside-VM pressure (container OOMs, CPU queueing at the VM's vCPU cap) is invisible to host signals. The only host-side views of it are the Engine API stats endpoint and the VM process's CPU (capped at CPU limit × 100%).
  - A tgk group of Docker-heavy e2e tests can be saturated at the VM's CPU cap while the host shows plenty of idle CPU. Increasing concurrency then does not help. That case needs the Engine API, or a per-group "Docker-bound" flag.
- WSL2 engine: containers share the WSL VM kernel with the user's distro (quoted in §2.4). **[INFERENCE]** Inside WSL, `/proc/pressure` covers Docker containers too.

---

### 7. What tgk can read cheaply every 2 s

| Signal | Linux source | macOS source | Cost / notes |
|---|---|---|---|
| CPU saturation | `/proc/pressure/cpu` (`some avg10/avg60`, `total`) | `host_statistics(HOST_LOAD_INFO)` → Mach `avenrun[0..2]` (5/30/60 s) ÷1000; `sysctlbyname("vm.loadavg")` | 1 small read or 1 Mach call. Diff PSI `total`. |
| CPU utilization | `/proc/stat` first line (what sysinfo does) | `host_processor_info(PROCESSOR_CPU_LOAD_INFO)` (sysinfo) | Keep it, but subtract steal on Linux. |
| Memory pressure | `/proc/pressure/memory` (`some`, `full`) | `sysctlbyname("kern.memorystatus_vm_pressure_level")` → 1/2/4; optionally a `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE` source for push | Trivial. |
| Memory headroom | `/proc/meminfo` `MemAvailable` (sysinfo `available_memory`) | `sysctlbyname("kern.memorystatus_level")` (% free); `host_statistics64(HOST_VM_INFO64)` | Trivial. |
| Thrash / paging rates | `/proc/vmstat`: `pswpin`, `pswpout`, `pgscan_direct`, `allocstall_*`, `workingset_refault_*`, `pgmajfault` | `vm_statistics64`: `decompressions`, `compressions`, `swapins`, `swapouts`, `pageins`, `pageouts` | One ~5 KB read on Linux; one Mach call on macOS (rate-limited to ≥2 calls/s per flavor). |
| IO saturation | `/proc/pressure/io` | No PSI equivalent. **[INFERENCE]** Use `pageins` rate as a weak proxy. | — |
| Per-run CPU total | cgroup `cpu.stat usage_usec` (if per-run scope); otherwise root `/proc/<pid>/stat` `utime+stime+cutime+cstime` plus live descendants | `proc_pid_rusage(pid, RUSAGE_INFO_V2)` `ri_user_time + ri_system_time + ri_child_*` | Includes reaped children. Far cheaper than refreshing all processes. |
| Per-run memory | cgroup `memory.current`, `memory.peak` | Sum `ri_phys_footprint` over the tree (`proc_pid_rusage`); or `ru_maxrss` at exit | `memory.peak` captures transient peaks that 2 s sampling misses. |
| Per-run stall | cgroup `cpu.pressure` / `memory.pressure` / `io.pressure` | — | Linux with systemd user manager only. |
| Per-run CPU wait (no cgroup) | Σ `/proc/<pid>/schedstat` field 2 | — | Needs `CONFIG_SCHED_INFO`; loses exited processes. |
| Docker | `/sys/fs/cgroup/system.slice/docker-*.scope/{cpu.stat,memory.current,*.pressure}` or `/sys/fs/cgroup/docker/*/…` | Engine API `/containers/{id}/stats?stream=false&one-shot=true` over `~/.docker/run/docker.sock` ([INFERENCE] the socket path is not verified here); VM process CPU | The API is an HTTP call per container, so run it at a lower rate, for example 10 s. |

Rust access **[INFERENCE]**: Linux needs only `std::fs::read` of the small pseudo-files above, with no new crate. macOS needs `libc::sysctlbyname`, `libc::host_statistics64` / `host_statistics` with `HOST_VM_INFO64` / `HOST_LOAD_INFO` (sysinfo already links `libc` and uses `host_statistics64`, [apple/system.rs L185-L190](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/system.rs#L185-L190)), and `libc::proc_pid_rusage`.

---

### 8. Implications for tgk

Ranked; each item lists its evidence. Thresholds are **[INFERENCE] starting values** to be tuned, chosen between senpai's "barely noticeable" target (~0.17% memory some) and oomd's kill thresholds (60–80% full).

#### R1. Replace utilization triggers with saturation triggers (Linux: PSI; macOS: pressure level + run queue)
Evidence: USE method (§1); PSI semantics (§2.1); XNU pressure levels (§4.1); macOS load excludes I/O waits (§4.3).

**Linux (PSI present):**

| Decision | Condition (all evaluated on the 60 s average unless noted) |
|---|---|
| **May increase** (necessary, not sufficient) | `memory.some.avg60 < 0.5%` and `memory.full.avg60 < 0.1%` and `io.full.avg60 < 5%` and `cpu.some.avg60 < 20%`. In addition, the R3 headroom check must pass. |
| **Hold** | Anything in between. |
| **Decrease** | Any of these, sustained for ≥ 60 s by the oomd-style `hit_start` rule (reset on the first sample below): `memory.full.avg10 > 5%`; `memory.some.avg10 > 20%`; `io.full.avg10 > 25%`; `cpu.some.avg10 > 60%`. For the CPU case, also require that the stalled time is attributable to tgk runs (R4). CPU queueing alone does not lose batch throughput, but it does cause e2e timeouts and IDE lag. |

**macOS:**

| Decision | Condition |
|---|---|
| **May increase** | `kern.memorystatus_vm_pressure_level == 1` throughout the window; `swapins` and `swapouts` deltas ≈ 0; Mach 30 s load / `ncpu_perf` < 0.8. |
| **Hold** | Level == 2 (Warning) at any point; or `decompressions` rate high (more than about 1% of RAM pages per minute, to be tuned); or load/ncpu between 0.8 and 1.5. |
| **Decrease** | Level == 4 (Critical) for ≥ 30 s; or `swapins` rate > 0 sustained for ≥ 60 s with level ≥ 2; or 60 s load / ncpu > 1.5 sustained for ≥ 2 min, attributable to tgk. |

**Fallback (Linux without PSI: old kernel or `psi=0`):**
- Memory: rates of `pswpin`, `pgscan_direct` and `allocstall_*` from `/proc/vmstat`, plus `workingset_refault_anon` rate (thrash).
- CPU: `procs_running` or per-run `schedstat` wait share.
- Never the swap *level*.

**Hard floor on both OSes:** `MemAvailable` (Linux) or `memorystatus_level` (macOS) below 10% of RAM blocks increases.

#### R2. Add hysteresis, persistence, post-change delay and asymmetry (the anti-flap core)
Evidence: systemd-oomd `hit_start`/duration, 15 s post-action delay and "pressure counters are lagging" (§2.5); oomd's 60 s plus 10 s confirmation and fast-fall check (§2.5); senpai's grace ticks and asymmetric probe/backoff (§2.5); XNU's own 1.2×/1.4× falling thresholds (§4.1).

**[INFERENCE] concretely:**
- Use separate enter and exit thresholds (R1 already has a gap between "increase" and "decrease").
- A condition must hold continuously for its duration. Use PSI `total` deltas or the `avg60` EWMA, not averages of instantaneous samples.
- After any accepted change for group G, freeze suggestions for G until at least one full run *started after the change* has completed, with a minimum of N minutes. Before that point, the new level's effect is not observable.
- Remember dismissals per (group, direction) and back off exponentially. Never suggest the opposite direction for G within the observation window of the previous suggestion unless a *decrease* trigger fires; safety wins.
- Increase by +1 only after a long clean streak. Decrease immediately, possibly by more than 1, when memory full pressure appears.

#### R3. "Does one more run fit?" should use measured per-run *peaks* against *available* headroom, not averages of shares
Evidence: MemAvailable semantics (§3.1); `memory.peak` (§2.3); sysinfo's RSS double-counting and short-lived-process blind spot (§5).

**[INFERENCE]**
- Fit rule: `peak_mem(G) × 1.2 ≤ MemAvailable − reserve`, with reserve = max(10% RAM, 2 GiB) for the user's IDE.
- Measure `peak_mem(G)` per run:
  1. cgroup `memory.peak`;
  2. otherwise the maximum over samples of the tree's summed PSS-free RSS;
  3. otherwise `ru_maxrss`.

  Use a high percentile (p90) of recent runs, not the mean.
- For CPU, use cumulative CPU-seconds ÷ wall-seconds per run (`usage_usec`, `cutime`-inclusive root times, or `getrusage(RUSAGE_CHILDREN)` at exit). It tells you the average cores used. It is not the instantaneous share sampled at 2 s.

#### R4. Fix attribution so decreases target the group actually causing pressure
Evidence: Docker processes are outside the run tree, and Docker cgroup paths are documented (§6). Per-cgroup PSI exists (§2.3). Root `cutime` includes reaped children (§3.3).

**[INFERENCE]**
- Linux with a systemd user manager: launch each run in a transient scope (`systemd-run --user --scope --collect --unit tgk-<group>-<id>` or the D-Bus equivalent). Then per-run `cpu.pressure some` directly says "this run spent X% of time waiting for CPU". That is the ideal decrease signal, and `cpu.stat`/`memory.peak` come for free.
- When there is no user manager (this WSL2 shell is in `/non-systemd`), fall back to the process tree plus root `cutime`/`cstime`.
- Pick the decrease target by *cumulative* resource use over the window (CPU-seconds and peak memory). The current rule uses *instantaneous* CPU, which is noise at 2 s sampling given compile/IO phases.
- Docker:
  - Linux native: account a "docker" bucket from `docker-*.scope` cgroups and charge it to groups whose runs overlapped, or label-map containers to runs.
  - Docker Desktop (macOS/Linux): treat Docker-heavy groups as bounded by the VM's CPU and memory limits, readable via the Engine API. Host idle CPU is not evidence that such a group can grow.

#### R5. Stop using these as triggers
Evidence: §3.2, §4.2, §5.

- **Swap growth > 64 MiB.** It is a ratcheting level; use swap-*in* rate or PSI.
- **`used_memory/total` with the same thresholds on both OSes.** The formulas differ per OS; macOS "used" includes compressed memory and Linux's excludes reclaimable cache.
- **5-minute average CPU < 60%** as an increase trigger. It hides bursts (Gregg) and, combined with the missing Docker CPU, produces "increase, then decrease 5 minutes later".
- **Raw `global_cpu_usage` inside VMs.** It counts steal as busy, so subtract steal or ignore it.

**[INFERENCE] Likely cause of the reported flapping.** Per-run CPU shares are underestimated: short-lived processes read as 0 CPU and container CPU is not in the tree. So "fits under 60%" passes, +1 is suggested, and the next window's *system* CPU (which does include containers and compiles) crosses 90%. Then −1 is suggested for whichever group happened to have the highest instantaneous CPU, with no direction memory and only a per-group cooldown.

#### Pitfalls and limits, Linux vs macOS
- **PSI may be absent.** Probe `/proc/pressure/memory` at startup and fall back per R1. System-level `cpu full` is always 0. Per-cgroup PSI can be disabled via `cgroup.pressure`.
- **WSL2.** PSI is VM-scoped and MemTotal is the `.wslconfig` cap (default 50% of Windows RAM). Windows-side contention appears only as steal and latency. Docker Desktop's WSL engine shares the same VM, so its load *is* visible.
- **macOS has no IO-pressure or CPU-PSI equivalent.** Load average (runnable only) and the memory-pressure level are the main signals. `host_statistics*` is rate-limited and cached globally for third-party binaries, so keep one call per flavor per 2 s and compute rates over ≥ 10 s.
- **macOS memory-pressure level is coarse** (three values) and already has kernel hysteresis. Pair it with `swapins`/`decompressions` rates to see trends before Critical.
- **Apple Silicon heterogeneity.** Global CPU% and `ncpu` mix E-cores and P-cores; normalize by `hw.perflevel0.logicalcpu` for CPU-heavy groups.
- **Docker Desktop on both OSes** hides container pressure inside a VM. Host signals bound only the VM's footprint. Use the Engine API, at a lower sampling rate, for Docker-bound groups.
- **sysinfo `cpu_usage`** scale is 100 per core, and processes need two or three refreshes before they report. Do not treat summed tree CPU as complete; prefer cumulative counters.

---

## Appendix B: Stabilizing tgk concurrency suggestions: what real control loops do

_Section references (§n) in this appendix point to its own sections._

Scope: how production autoscalers and concurrency limiters avoid oscillation (Kubernetes HPA/VPA, Netflix concurrency-limits, TCP AIMD/Vegas, BGP route-flap damping, Google SRE alerting), why tgk's current suggestion loop flip-flops, and a concrete, ranked stabilization scheme for tgk.

Conventions: **FACT** = cited from primary source (source code pinned to a tag/commit, RFC, official docs, author paper). **[INFERENCE]** = my reasoning about applicability to tgk. Line anchors are to pinned revisions:
Kubernetes `v1.38.0` (latest release at time of writing), autoscaler `vertical-pod-autoscaler-1.8.1`, Netflix concurrency-limits commit `78a74b98`, Linux `v6.12`, XNU `xnu-12377.121.6`, sysinfo `v0.40.5` (the version in tgk's `Cargo.lock`).

---

### 0. TL;DR

1. Every mature loop here separates **"what the metric says right now"** from **"what we act on"**. HPA records every raw recommendation and acts on the **max over the last 300 s** for scale-down and the **min over the up-window** for scale-up ([horizontal.go L1259-L1314][hpa-stab]). It also refuses to act inside a **±10 % dead band** ([replica_calculator.go L56-L57][hpa-within], [defaults L52-L53][hpa-ctrl-defaults]). And it refuses any action that would **reverse direction** once uncertain data is filled in conservatively ([L150-L160][hpa-flip]).
2. They size on **high percentiles plus margins, not means**. VPA uses the p90 of a decaying histogram (half-life 24 h) plus a 15 % margin, and memory **peaks** per interval rather than averages ([config.go L125-L135][vpa-cfg], [aggregations_config.go L67-L81][vpa-agg]). They also scale confidence with how much history exists ([estimator.go L180-L205][vpa-conf]).
3. They gate on **evidence of demand**. Netflix's limiters and TCP-style loops never raise a limit when the limit isn't being used (`inflight * 2 < limit` → no change). See [VegasLimit L288][vegas-update] and [Gradient2Limit L298][g2-update]. They detect overload from **queueing (latency inflation)**, not utilization.
4. They **remember and damp repeated flips**. BGP route-flap damping adds a penalty per flap that decays exponentially. It suppresses above a cutoff and reuses below a lower reuse threshold, and the half-life must be "considerably longer than the period of the route flap" ([RFC 2439 §4.3][rfc2439-43]).
5. They require **sustained evidence in two windows**. SRE multiwindow alerts need both a long window and a short window (1/12 of the long one) over threshold ([SRE workbook §6][sre-mw]). Borgmon alerts must hold "at least two rule evaluation cycles" ([SRE book ch.10][sre-pa]).
6. tgk breaks nearly all of these. It acts on a 5-min **mean** of a bursty signal, with no dead band around the action's own effect and no stabilization of recommendations. Its cooldown is direction-agnostic, starts at **creation** (not acceptance), and never resets the window at the change. It keeps no memory of dismissals or reversals. It blames the **instantaneously** hottest tgk group for load that may come from the IDE or from Docker. The headline fix: HPA-style stabilization plus a "no-flip" invariant (the post-change prediction must stay inside the band), and RFC-2439-style memory. Details in §7.

---

### 1. Kubernetes HorizontalPodAutoscaler (HPA)

#### 1.1 Core formula and tolerance (dead band)

- **FACT**: The documented formula is `desiredReplicas = ceil[currentReplicas × currentMetricValue / desiredMetricValue]`. "The control plane skips any scaling action if the ratio is sufficiently close to 1.0 (within a configurable tolerance, 0.1 by default)" ([HPA docs, Algorithm details][hpa-doc-alg]).
- **FACT** (code): the resource path computes `usageRatio` over **ready** pods and returns `int32(math.Ceil(usageRatio * float64(readyPodCount)))` ([replica_calculator.go L110-L118][hpa-ceil]). The tolerance test is asymmetric-capable:
  ```go
  func (t Tolerances) isWithin(usageRatio float64) bool {
      return (1.0-t.scaleDown) <= usageRatio && usageRatio <= (1.0+t.scaleUp)
  }
  ```
  ([replica_calculator.go L56-L57][hpa-within]). Default global tolerance: `obj.HorizontalPodAutoscalerTolerance = 0.1` ([controller defaults L52-L53][hpa-ctrl-defaults]).
- **FACT** (KEP-4951, configurable tolerance): this adds `behavior.scaleUp.tolerance` / `behavior.scaleDown.tolerance` (`*resource.Quantity`). When unset, they fall back to the global `--horizontal-pod-autoscaler-tolerance` ([types.go L224-L235][hpa-types]; selection logic in [`tolerancesForHpa` L1577-L1591][hpa-tolfn]). The API comment gives the semantics: "with a memory consumption target of 100Mi, and scale-down and scale-up tolerances of 5% and 1% respectively, scaling will be triggered when the actual consumption falls below 95Mi or exceeds 101Mi" ([types.go L224-L232][hpa-types]). Feature gate `HPAConfigurableTolerance`: Alpha 1.33 (off), Beta 1.35 (on), GA 1.37 (locked on) ([kube_features.go L1689-L1693][hpa-gate]; [kep.yaml][kep4951-yaml]). The KEP's motivation is that a single 10 % band is "too coarse grained in a number of scenario" ([KEP-4951 README][kep4951]).

#### 1.2 Conservative treatment of missing / not-ready data (bias against acting)

- **FACT**: pods are partitioned in `groupPods` ([L419-L462][hpa-group]):
  - Deleted or terminal pods → ignored.
  - `Pending` pods → unready.
  - No metric → missing.
  - CPU only: a pod is unready if it is still inside `cpuInitializationPeriod` (default **5 min**) and either not Ready or "one window of metric wasn't collected since last state transition".
  - After that period, a pod is unready if it is unready and never became ready within `delayOfInitialReadinessStatus` (default **30 s**).
  - Defaults: [controller defaults L47-L50][hpa-ctrl-defaults].
- **FACT**: the ratio is then recomputed conservatively ([L121-L142][hpa-missing]):
  - On a **scale-down**, missing pods are treated as using `max(100, targetUtilization)` % of request: "on a scale-down, treat missing pods as using 100% (all) of the resource request".
  - On a **scale-up**, missing pods count as 0 %.
  - Unready pods count as 0 % when scaling up.
- **FACT** (the "no-flip" rule): "return the current replicas if the change would be too small, or if the new usage ratio would cause a change in scale direction". In code: `if tolerances.isWithin(newUsageRatio) || (usageRatio < 1.0 && newUsageRatio > 1.0) || (usageRatio > 1.0 && newUsageRatio < 1.0)`. A second check guards against the pod-count change flipping direction ([L150-L160][hpa-flip]). The docs put it this way: "If the new ratio reverses the scale direction, or is within the tolerance, the controller doesn't take any scaling action" ([docs][hpa-doc-alg]).
- **FACT**: with multiple metrics the controller takes the max desired count, but "if any of these metrics cannot be converted … and a scale down is suggested by the metrics which can be fetched, scaling is skipped" ([docs][hpa-doc-alg]). In code: `if invalidMetricsCount >= len(metricSpecs) || (invalidMetricsCount > 0 && replicas < specReplicas)` → error/no change ([horizontal.go L392-L421][hpa-invalid]).

#### 1.3 Stabilization window (the main anti-flapping mechanism)

- **FACT** (docs, §"Stability of workload scale"): "the number of replicas keeps fluctuating frequently due to the dynamic nature of the metrics evaluated. This is sometimes referred to as thrashing, or flapping. It's similar to the concept of hysteresis in cybernetics" ([docs #flapping][hpa-doc-flap]).
- **FACT** (defaults): scale-down window **300 s** (`HorizontalPodAutoscalerDownscaleStabilizationWindow = 5 * time.Minute`, [controller defaults L44][hpa-ctrl-defaults]). Scale-up window **0 s** (`scaleUpStabilizationSeconds int32` zero value, [API defaults L32-L36][hpa-api-defaults]). The window can be set from 0 to 3600 s ([types.go L202-L209][hpa-types]). Sync period: **15 s** ([controller defaults L41][hpa-ctrl-defaults]).
- **FACT** (exact algorithm, [`stabilizeRecommendationWithBehaviors` L1259-L1314][hpa-stab]). On every sync, with `raw` = this cycle's unstabilized desired count:
  ```text
  upRec   = min(raw, every stored rec with timestamp > now - upWindow)
  downRec = max(raw, every stored rec with timestamp > now - downWindow)
  rec = currentReplicas
  if rec < upRec:   rec = upRec      // scale up only to the LOWEST recent recommendation
  if rec > downRec: rec = downRec    // scale down only to the HIGHEST recent recommendation
  store (raw, now)  // overwrite one entry older than both windows, else append
  ```
  The recommendation list starts as `{currentReplicas, now}` the first time an HPA is seen ([L807-L808][hpa-init]). The legacy (no `behavior`) path keeps only the downscale max ([`stabilizeRecommendation` L1085-L1107][hpa-stab-legacy]). The docs describe the effect: the result "approximates a rolling maximum, and avoids having the scaling algorithm frequently remove Pods only to trigger recreating an equivalent Pod just moments later" ([docs #stabilization-window][hpa-doc-stab]).
- **[INFERENCE]** Key property: with an up-window W, the system only scales up if **every** raw recommendation in the last W asked for more ("sustained evidence"). With a down-window, it only scales down to a level that **all** of the last W's recommendations would accept. Raw recommendations are stored even when not acted on, so the window holds the signal history and not the action history.

#### 1.4 Rate-limit policies (behavior API)

- **FACT**: order of operations: stabilize first, then rate-limit (`convertDesiredReplicasWithBehaviorRate`), then min/max ([L1146-L1170][hpa-norm], [L1319][hpa-rate]).
- **FACT**: each policy is `{Type: Pods|Percent, Value, PeriodSeconds}`. Over the period, `periodStartReplicas = current − addedInPeriod + deletedInPeriod`:
  - Pods policy: `proposed = periodStartReplicas ± Value`.
  - Percent policy: `ceil(periodStartReplicas × (1 + Value/100))` up, `periodStartReplicas × (1 − Value/100)` down.
  - `selectPolicy` picks `Max` (default, the largest change), `Min`, or `Disabled` ([L1436-L1462][hpa-uplimit], [L1465-…][hpa-downlimit]; per-period event sums in [L1182-L1193][hpa-period]).
- **FACT** (defaults, [API defaults L27-L64][hpa-api-defaults]):
  - Scale-up: `{Pods 4 / 15 s, Percent 100 / 15 s}`, `selectPolicy Max`, window 0.
  - Scale-down: `{Percent 100 / 15 s}`, window = controller flag (300 s).
  - Legacy path cap: `scaleUpLimitFactor = 2.0`, `scaleUpLimitMinimum = 4.0` ([L64-L65][hpa-const]).
- **[INFERENCE]** HPA is deliberately **asymmetric**: it scales up fast and down slowly, because under-capacity hurts users. tgk's cost asymmetry is different (see §7). Over-subscribing a laptop causes thrashing, flaky e2e timeouts and a sluggish IDE, which are worse than a queued run. So tgk should be **slow to increase, quick to decrease on hard pressure only**.

---

### 2. Kubernetes Vertical Pod Autoscaler recommender (VPA 1.8.1)

#### 2.1 Data model

- **FACT**: metrics are fetched every **1 min** (`MetricsFetcherInterval: 1 * time.Minute`, [config.go L115][vpa-cfg-int]).
- **FACT** (CPU): each usage sample is added to a **decaying histogram** with constant weight `minSampleWeight = 0.1` ([aggregate_container_state.go L251-L262][vpa-cpu-sample]; constant at [aggregations_config.go L62][vpa-agg]).
- **FACT** (decay): "The weight of each sample is multiplied by the factor of 2^((sampleTime - referenceTimestamp) / halfLife)". This means newer samples weigh exponentially more. The reference timestamp is shifted forward when the exponent reaches `maxDecayExponent = 100` ([decaying_histogram.go L28-L45, L109-L120][vpa-dh]). Default half-life is **24 h** for both CPU and memory (`DefaultCPUHistogramDecayHalfLife = time.Hour * 24`, `DefaultMemoryHistogramDecayHalfLife = time.Hour * 24`, [aggregations_config.go L74-L77][vpa-agg]).
- **FACT** (buckets): exponential buckets, each 5 % wider (`DefaultHistogramBucketSizeGrowth = 0.05`, [L72][vpa-agg]):
  - CPU range 0.01 to 1000 cores: `NewExponentialHistogramOptions(1000.0, 0.01, 1.+growth, epsilon)` ([L94][vpa-agg]).
  - Memory range 1e7 to 1e12 bytes ([L106][vpa-agg]).
  - Percentile returns the **upper end** of the bucket where cumulative weight first reaches `p × totalWeight` ([histogram.go L160-L180][vpa-hist]), which is a slight over-estimate by design.
- **FACT** (memory = peaks, not samples): "Each container aggregates one peak per aggregation interval". When a new sample exceeds the current interval's peak, the old peak is subtracted and the new one added ([container.go L150-L203][vpa-mem-peak]). The interval is **24 h** and the window is **8 intervals** (`DefaultMemoryAggregationInterval = time.Hour * 24`, `DefaultMemoryAggregationIntervalCount = 8`, [L67-L70][vpa-agg]). Window length = interval × count ([L85-L87][vpa-agg]).

#### 2.2 Estimators (exact constants)

- **FACT** ([config.go L125-L135][vpa-cfg]):
  - `SafetyMarginFraction: 0.15`
  - `PodMinCPUMillicores: 25`, `PodMinMemoryMb: 250`
  - `TargetCPUPercentile: 0.9`, `LowerBoundCPUPercentile: 0.5`, `UpperBoundCPUPercentile: 0.95`
  - `TargetMemoryPercentile: 0.9`, `LowerBoundMemoryPercentile: 0.5`, `UpperBoundMemoryPercentile: 0.95` (memory percentiles are taken over the per-interval **peaks** histogram, [estimator.go `GetMemoryEstimation`][vpa-est])
  - `ConfidenceIntervalCPU/Memory: 24h`
- **FACT** (margin): `estimate = base + base × marginFraction`, i.e. ×1.15 ([estimator.go `cpuMarginEstimator`][vpa-est]; wiring [recommender.go L142-L148][vpa-rec]).
- **FACT** (confidence from history length):
  ```go
  lifespanInDays := float64(s.LastSampleStart.Sub(s.FirstSampleStart)) / float64(confidenceInterval)
  samplesAmount  := float64(s.TotalSamplesCount) / confidenceInterval.Minutes()
  return math.Min(lifespanInDays, samplesAmount)
  // scaled = base * (1 + multiplier/confidence)^exponent
  ```
  ([estimator.go L180-L205][vpa-conf]). Upper bound uses `(1.0, +1.0)` and lower bound uses `(0.001, −2.0)` ([recommender.go L150-L178][vpa-rec]). The source comments list the resulting multipliers: upper "No history: *INF … 12h history: *3 … 24h history: *2 … 1 week history: *1.14"; lower "No history: *0 … 5m history: *0.6 … 30m history: *0.9 … 60m history: *0.95".
- **FACT** (minimum): per-pod minimums are split evenly across containers (`fraction := 1.0 / len(containers)`) and applied as a floor ([recommender.go L85-L100][vpa-rec-min]).
- **FACT** (OOM bump): `memoryNeeded = max(memoryUsed + OOMMinBumpUp, memoryUsed × OOMBumpUpRatio)` with `memoryUsed = max(request, memoryPeak)` ([container.go L206-L229][vpa-oom]). Defaults: `DefaultOOMBumpUpRatio = 1.2` and `DefaultOOMMinBumpUp = 100 * 1024 * 1024` ([aggregations_config.go L79-L81][vpa-agg]). The OOM is injected as an artificial **peak** sample, so it shows up in the p90 of peaks.

#### 2.3 VPA's built-in hysteresis (updater)

- **FACT**: the updater only evicts (i.e., acts) when one of these holds ([update_priority_calculator.go L130-L148][vpa-upd]):
  - (a) the current request is **outside [lowerBound, upperBound]** (the `outsideRecommendedRange` test, [priority_processor.go L70-L77][vpa-prio]);
  - (b) the pod has lived **≥ PodLifetimeUpdateThreshold (12 h)** *and* the relative diff ≥ **MinChangePriority (0.1)**;
  - (c) a "quick OOM" within **EvictAfterOOMThreshold (10 min)**.

  Defaults: `DefaultUpdateThreshold: 0.1`, `PodLifetimeUpdateThreshold: time.Hour * 12`, `EvictAfterOOMThreshold: 10 * time.Minute` ([updater config.go L77-L79][vpa-upd-cfg]).
- **[INFERENCE]** This is a textbook hysteresis band that widens when history is short (the confidence multipliers). It has a **dwell time** (12 h) and a **minimum change** (10 %), plus a fast path for a hard-failure signal (OOM). tgk can copy that shape directly: a `[lower, upper]` band for each group's `max`, a dwell after any change, and a fast path for swap-in/PSI/OOM.

---

### 3. Netflix concurrency-limits and the TCP algorithms behind them

Design premise (**FACT**, [README L7-L16][cl-readme]): "we should be thinking in terms of concurrent requests where we apply queuing theory to determine the number of concurrent requests a service can handle before a queue starts to build up, latencies increase…". "We can use latency measurements to determine when queuing happens." "We can use timeouts and rejected requests to aggressively back off." Little's law: `Limit = Average RPS * Average Latency`.

#### 3.1 AIMDLimit ([AIMDLimit.java][cl-aimd])

- **FACT**: defaults `minLimit = 20, initialLimit = 20, maxLimit = 200, backoffRatio = 0.9, timeout = 5 s`. `backoffRatio` must be in `[0.5, 1.0)` ([L33-L38, L56][cl-aimd]).
- **FACT** update ([L101-L112][cl-aimd-upd]):
  ```java
  if (didDrop || rtt > timeout)      currentLimit = (int)(currentLimit * backoffRatio);
  else if (inflight * 2 >= currentLimit) currentLimit = currentLimit + 1;
  return min(maxLimit, max(minLimit, currentLimit));
  ```
  It increases only when **at least half the limit is in use**, so there is no growth when the limit is not binding.
- **FACT** (TCP origin, [RFC 5681 §3.1][rfc5681]): congestion avoidance adds "roughly 1 full-sized segment per round-trip time", RECOMMENDED as `cwnd += SMSS*SMSS/cwnd` (eq. 3). On loss detected by the retransmission timer, `ssthresh = max (FlightSize / 2, 2*SMSS)` (eq. 4).

#### 3.2 VegasLimit ([VegasLimit.java][cl-vegas])

- **FACT** (definition, Javadoc L32-L41): `queue_use = limit − BWE×RTTnoLoad = limit × (1 − RTTnoLoad/RTTactual)`.
- **FACT** defaults ([L48-L58][cl-vegas-def]):
  - `initialLimit 20`, `maxConcurrency 1000`, `smoothing 1.0`, `probeMultiplier 30`
  - `alpha = 3·log10(limit)`, `beta = 6·log10(limit)`, `threshold = log10(limit)`
  - `increase = limit + log10(limit)`, `decrease = limit − log10(limit)`
  - `log10` here is `max(1, (int)log10(i))` ([Log10RootIntFunction L17][cl-log10]), so below 100 the values are alpha=3, beta=6, threshold=1, step=1.
- **FACT** update ([L249-L319][cl-vegas-update]):
  1. Re-probe `rtt_noload` when `probeCount ≥ jitter[0.5,1) × probeMultiplier × limit` ([L244-L246][cl-vegas-probe]). Also lower it on any new minimum.
  2. `queueSize = ceil(limit × (1 − rtt_noload/rtt))`.
  3. Branches:
     - drop → decrease;
     - **`inflight * 2 < limit` → return unchanged ("Prevent upward drift if not close to the limit")**;
     - `queueSize ≤ threshold` → `limit + beta`;
     - `< alpha` → increase;
     - `> beta` → decrease;
     - otherwise **no change (the alpha…beta dead band)**.
  4. `newLimit = (1−smoothing)·old + smoothing·new`, clamped to `[1, maxLimit]`.
- **FACT** (original paper, Brakmo & Peterson, "TCP Vegas: End to End Congestion Avoidance on a Global Internet", IEEE JSAC 13(8), 1995, doi:10.1109/49.464716, [author PDF §3.2][vegas-paper]):
  - `Expected = WindowSize / BaseRTT`, with BaseRTT the minimum measured RTT. `Diff = Expected − Actual`.
  - Two thresholds α < β "roughly corresponding to having too little and too much extra data in the network".
  - Increase linearly when Diff < α, decrease linearly when Diff > β, otherwise leave the window unchanged.
  - Expressed in buffers: "we set α to one and β to three".

#### 3.3 Gradient2Limit ([Gradient2Limit.java][cl-g2])

- **FACT** defaults ([L75-L83][cl-g2-def]): `initialLimit 20, minLimit 20, maxConcurrency 200, smoothing 0.2, queueSize = 4, longWindow = 600, rttTolerance = 1.5`.
- **FACT**: long-term RTT is `new ExpAvgMeasurement(longWindow, 10)` ([L270][cl-g2-update]). That is a simple mean for the first 10 samples, then an EMA with `factor = 2.0 / (n + 1)` = 2/601 ([ExpAvgMeasurement L35-L48][cl-ema]).
- **FACT** update ([L278-L322][cl-g2-update]):
  ```java
  shortRtt = rtt;  longRtt = longRttEma.add(rtt);
  if (longRtt / shortRtt > 2) longRttEma *= 0.95;        // fast recovery after prolonged overload
  if (inflight < estimatedLimit / 2) return estimatedLimit; // "Don't grow the limit if we are app limited"
  gradient = max(0.5, min(1.0, tolerance * longRtt / shortRtt));
  newLimit = estimatedLimit * gradient + queueSize;
  newLimit = estimatedLimit * (1 - smoothing) + newLimit * smoothing;
  newLimit = max(minLimit, min(maxLimit, newLimit));
  ```
  Rationale (Javadoc L32-L50): average RTT is used instead of minimum because "RPC methods can be very bursty", and "using minimum can result in an bias towards an impractically low base RTT resulting in excessive load shedding". The README adds that "Divergence duration is used as a proxy to identify a queueing trend" ([README §Gradient2][cl-readme]).

#### 3.4 WindowedLimit ([WindowedLimit.java][cl-win])

- **FACT**: defaults `minWindowTime = 1 s, maxWindowTime = 1 s, minRttThreshold = 100 µs, windowSize = 10` ([L30-L37][cl-win]). The default sample window is `AverageSampleWindowFactory` ([L48][cl-win]).
- **FACT** ([L132-L168][cl-win-sample]):
  - Samples with `rtt < minRttThreshold` are dropped.
  - Samples accumulate until `endTime > nextUpdateTime`, which is set to `endTime + min(max(2 × candidateRtt, minWindowTime), maxWindowTime)`.
  - The aggregated window goes to the delegate limit **only if** it holds `≥ windowSize` samples (`isWindowReady`).
- **[INFERENCE]** The pattern for tgk: a decision window must be **at least ~2× the response time of the thing being measured**, and it needs a **minimum sample count** before it may drive a decision. tgk's "response time" is a run's duration (minutes), not the 2 s sampling interval.

---

### 4. Hysteresis, dead bands, dwell time, rate limiting, flap damping

#### 4.1 Control-theory basis

- **FACT** (Åström & Murray, *Feedback Systems*, 2nd ed., [author PDF][fbs], §1.6 pp. 1-18–1-19):
  - On-off control "typically results in a system where the controlled variables oscillate".
  - "It is common to make modifications by introducing either a dead zone or hysteresis". With hysteresis "the output depends on the value of past inputs".
  - "The reason why on-off control often gives rise to oscillations is that the system overreacts since a small change in the error makes the actuated variable change over the full range."
- **FACT** (same book, §14, p. 14-14): "Time delays … require that the bandwidth and the crossover frequencies be sufficiently small" (`ω_gc·τ ≤ φ_ap`). §10 adds: "there is a delay between applying an input and seeing its effect".
- **[INFERENCE]** tgk's ±1 suggestion is an on-off actuator with an integer step that is large relative to small `max` values (+1 on max=2 is +50 %). The effect of a change shows up only after queued runs start and pass through their phases (minutes to tens of minutes). So the decision rate (one per 30 s, 10-min cooldown) must be slow relative to that delay. The band must also be wider than one step's effect.

#### 4.2 Built-in hysteresis in OS pressure signals

- **FACT** (Linux PSI, [psi.rst L40-L62][psi-a]):
  - "some" = share of time in which at least some tasks are stalled; "full" = share of time in which all non-idle tasks are stalled ("considered to be thrashing").
  - The ratios are tracked as averages over 10, 60 and 300 s windows.
  - Trigger monitors ([L96-L116][psi-b]):
    - windows are 500 ms to 10 s (unprivileged: multiples of 2 s);
    - "When activated, psi monitor stays active for at least the duration of one tracking window to avoid repeated activations/deactivations";
    - "Notifications … are rate-limited to one per tracking window."
- **FACT** (Borgmon, [SRE book ch.10 "Alerting"][sre-pa]): "alerts can 'flap' (toggle their state quickly); therefore, the rules allow a minimum duration for which the alerting rule must be true before the alert is sent. Typically, this duration is set to at least two rule evaluation cycles".

#### 4.3 BGP Route Flap Damping as a model for memory of decisions

- **FACT** (RFC 2439 §2.2, [link][rfc2439-22]): "There should be some memory of prior instability. The degree to which prior instability is considered should be gradually reduced as long as the route remains announced and stable." The figure of merit should be "cumulative rather than reflecting only the most recent event".
- **FACT** (§2.3/§4, [link][rfc2439-4]): exponential decay was chosen because `f(f(fom, t1), t2) = f(fom, t1+t2)`. Each withdrawal increments the figure of merit. While stable it decays `fom(t) = K · fom(t − Δt)`, with separate decay rates for reachable and unreachable.
- **FACT** (§4.2 parameters, [link][rfc2439-42]):
  - cutoff threshold: suppress above it;
  - reuse threshold: reuse below it;
  - maximum hold-down time `T-hold`;
  - decay half-life while reachable (`decay-ok`) and while unreachable (`decay-ng`).

  Ceiling (§4.5, [link][rfc2439-45]): as printed, `ceiling = reuse * (exp(T-hold/decay-half-life) * log(2))`. [INFERENCE] The intended value is `reuse × 2^(T-hold/half-life)`: the level that decays to `reuse` in exactly `T-hold`.
- **FACT** (§4.3 guidelines, [link][rfc2439-43]):
  - "The decay half life should be set to a time considerably longer than the period of the route flap it is intended to address. For example, if the decay is set to ten minutes and a route is withdrawn and readvertised exactly every ten minutes, the route would continue to flap if the cutoff was set to a value of 2 or above."
  - Flapping at 4× the decay rate gives 1, 1.84, 2.55, 3.14, … converging at ≈6.285.
  - "With cutoff and reuse thresholds of 1.5 and 0.75, routes would be suppressed after being declared unreachable 2-3 times and be used again after approximately 2 decay half life periods of stability."
- **FACT** (vendor defaults, RFC 7196 §3 Table 1, [link][rfc7196-3]): penalties withdrawal 1000, re-advertisement 0 (Cisco) / 1000 (Juniper), attribute change 500; suppress 2000 / 3000; half-life 15 min; reuse 750; max suppress 60 min.
- **FACT** (RFC 7196 §4/§6, [link][rfc7196-6]):
  - The 2000 default is "overly agressive" (sic). Thresholds should be "no less than 6,000", conservative "no less than 12,000". With 6000, "90% fewer prefixes are damped compared to use of a 2,000 threshold".
  - Implementations "MAY have a test mode where the operator can see the results … without actually damping" ("Calculate But Do Not Damp").
- **[INFERENCE]** Mapping to tgk:
  - route ↔ (group, direction) suggestion stream;
  - "withdrawal" ↔ a reversal (an increase followed by a decrease, or the reverse) or a user dismissal;
  - suppression ↔ not showing that suggestion;
  - reuse ↔ allowing it again after evidence has been stable.

  RFC 7196's experience applies directly: aggressive damping punishes well-behaved actors. So the thresholds should require repeated flips, and tgk should log would-be suggestions in a shadow mode for tuning.

---

### 5. Google SRE: actionable, symptom-based, multi-window evidence

- **FACT** ([SRE book ch.6 "Monitoring Distributed Systems"][sre-mon]):
  - "Every page should be actionable."
  - "Every page response should require intelligence. If a page merely merits a robotic response, it shouldn't be a page."
  - "When pages occur too frequently, employees second-guess, skim, or even ignore incoming alerts."
  - "it's better to spend much more effort on catching symptoms than causes; when it comes to causes, only worry about very definite, very imminent causes."
  - Rules "should be simple to understand and represent a clear failure".
- **FACT** ([SRE workbook ch.5 "Alerting on SLOs"][sre-slo]): the evaluation criteria are **precision, recall, detection time, reset time**. "Long reset times can lead to confusion or to issues being ignored."
  - **Duration clauses alone are not recommended** ([§3][sre-dur]): "If the metric even momentarily returns to a level within SLO, the duration timer resets. An SLI that fluctuates between missing SLO and passing SLO may never alert."
  - **Burn rate** ([§4][sre-burn]): budget consumed when the alert fires = `burn rate × alerting window size / period`. Example: 5 % of a 30-day budget in 1 h → burn rate 36.
  - **Multiwindow, multi-burn-rate** ([§6][sre-mw]): "A good guideline is to make the short window 1/12 the duration of the long window". Page on `rate1h > 14.4×SLO and rate5m > 14.4×SLO` or `rate6h > 6× and rate30m > 6×`. Ticket on `rate24h > 3× and rate2h > 3×` or `rate3d > 1× and rate6h > 1×`. The short window gives fast **reset**; the long window gives **precision**.
  - **Low traffic** ([§ "Low-Traffic Services…"][sre-slo]): "if a system receives 10 requests per hour, then a single failed request results in an hourly error rate of 10%". Options include requiring that "it takes more requests to qualify a single incident as a failure".
- **[INFERENCE]** tgk suggestions are pages with a human in the loop, and the user has to act on each one. They should be rare and actionable, and backed by symptom evidence in a form the user cares about ("runs waited a total of 18 min in the last hour"; "test runs got 1.6× slower while 3 ran at once"), not raw CPU%. A group with a handful of runs per hour is a low-traffic service: one waiter must not count as evidence.

---

### 6. Why the current tgk loop oscillates (controller analysis)

Current implementation (for reference):
- 2 s samples ([mod.rs L185][tgk-mod]) feed a 5-min deque ([state.rs L849-L882][tgk-rec]); evaluation runs every 30 s ([mod.rs L170][tgk-mod]).
- Rule ([state.rs L904-L940][tgk-eval]):
  - −1 if `avg cpu > 90 || avg mem > 85 || swap grew > 64 MiB`;
  - +1 if `avg cpu < 60 && avg mem < 70`.
- The decrease target is the group with the max **instantaneous** attributed CPU ([L943-L966][tgk-dec]). Increases go to **every** group that had a waiter at any sample in the last 5 min and whose mean per-run share "fits" ([L969-L986][tgk-inc]).
- The per-run share is `AVG(avg_cpu)` and `AVG(max_rss)` from history ([db.rs L269-L285][tgk-db]; live fallback `cpu_sum / samples`, [state.rs L117-L119][tgk-avg]).
- Cooldown: 10 min from suggestion **creation**, any direction, or while one is pending ([L897-L902][tgk-cool]). Accept/dismiss just remove the suggestion ([L757-L781][tgk-acc]).

| # | Failure mode in tgk | Mechanism | Principle violated (source) |
|---|---|---|---|
| F1 | **Action changes the measured signal; no prediction of post-change state.** The < 60 % reading partly *exists because* tgk is throttling the group (it had waiters). After +1, the extra run's load lands in the same metric that triggers −1. | Closed loop with integer actuator, on-off style. | On-off control oscillates; fix with dead zone/hysteresis ([Åström & Murray §1.6][fbs]). HPA refuses actions whose conservatively recomputed ratio flips direction ([replica_calculator L150-L160][hpa-flip]). |
| F2 | **Band smaller than one step's true effect.** The headroom check uses the **mean** per-run CPU (it includes idle/wait phases). A compile phase may use 3–4× that. So `cpu + mean_share < 60` passes while `cpu + peak_share > 90`. | Mean-sized step vs peak-sized effect. | VPA sizes on **p90 + 15 %** for CPU and on **per-interval peaks** for memory ([config.go L125-L135][vpa-cfg]; [container.go L150-L203][vpa-mem-peak]). HPA's tolerance band applies to the ratio *after* the change ([L56-L57][hpa-within]). |
| F3 | **Window shorter than the effect delay.** The 5-min mean straddles phases of bursty runs (compile → I/O → wait) and the effect of an accepted change. Two consecutive windows of the same steady workload can read 55 % and 92 %. | Window ≲ run duration; Nyquist-style aliasing of the phase cycle. [INFERENCE] | Time delay limits achievable bandwidth ([Åström & Murray §14][fbs]). Windowed decisions need ≥ 2× response time and a minimum sample count ([WindowedLimit L132-L168][cl-win-sample]). HPA ignores the CPU of pods inside a 5-min initialization period ([L419-L462][hpa-group]). |
| F4 | **No stabilization of recommendations.** Each 30 s tick acts on a fresh threshold crossing. Nothing requires that the recommendation *persisted*. | Level-triggered, memoryless. | HPA: max over 300 s for down, min over up-window for up ([L1259-L1314][hpa-stab]). Borgmon: "at least two rule evaluation cycles" ([SRE ch.10][sre-pa]). |
| F5 | **Direction-agnostic cooldown measured from creation, per group only.** With "increase A" at t=0 accepted at t=4 min, A's cooldown expires at t=10 min, only 6 min after the change took effect. A *different* group B can get "decrease" at any time, so the user sees "increase, then 5 minutes later decrease". The 5-min window also isn't reset at the change, so post-change decisions mix pre-change samples. | Cooldown ≠ dwell/settling time. | VPA dwell: no non-urgent change before 12 h lifetime and ≥ 10 % diff ([update_priority_calculator L130-L148][vpa-upd]). HPA rate policies count changes per period ([L1182-L1193][hpa-period]). PSI monitors stay active ≥ 1 window ([psi.rst L112-L116][psi-b]). |
| F6 | **No memory of accepted/dismissed/reversed decisions.** A dismissed suggestion comes back unchanged after 10 min. An increase followed by a decrease (a flap) carries no penalty, so the cycle repeats forever. | Memoryless re-triggering. | RFC 2439: cumulative, decaying penalty; suppress/reuse thresholds; half-life ≫ flap period ([§2.2][rfc2439-22], [§4.3][rfc2439-43]). SRE: noisy alerts get ignored ([ch.6][sre-mon]). |
| F7 | **Blaming tgk for non-tgk load.** The trigger is *system* CPU/mem, but the target is the tgk group with the highest *instantaneous attributed* CPU. Load from the user's IDE/compiles and from Docker containers (outside the run's process tree) raises system CPU without being attributable. A tgk group then gets decreased even though reducing it frees little. The group chosen may not even be at its max (so −1 changes nothing now). | Cause/symptom confusion; actuator not coupled to the disturbance. | SRE: alert on symptoms; "only worry about very definite, very imminent causes" ([ch.6][sre-mon]). HPA treats unknown data conservatively against acting ([L121-L142][hpa-missing]). |
| F8 | **Weak demand evidence (low traffic).** One waiter in one 2 s sample anywhere in 5 min qualifies for +1. Several groups can get +1 in the **same** tick, each assuming the whole headroom. | No minimum evidence; no joint budget. | Netflix/AIMD/Vegas only grow when the limit is actually binding (`inflight*2 ≥ limit`) ([AIMD L105-L109][cl-aimd-upd]; [Vegas L288][cl-vegas-update]; [Gradient2 L298][cl-g2-update]). SRE low-traffic guidance ([workbook ch.5][sre-slo]). WindowedLimit's `windowSize ≥ 10` ([L166-L168][cl-win-sample]). |
| F9 | **Utilization used as the harm signal.** 90 % CPU on a build box is often *good* (work getting done). Harm is queueing: runs getting slower, stalls, swap-ins. The swap rule uses the swap-used **level** delta. | Cause-based trigger. | Netflix: detect queueing via latency inflation, not utilization ([README][cl-readme]; Gradient2 `tolerance × longRtt/shortRtt` [L306][cl-g2-update]). PSI "some/full" stall time ([psi.rst][psi-a]). |
| F10 | **No confidence scaling.** A group with 2 historic runs is treated like one with 200. | Overconfident estimates. | VPA confidence multipliers `(1 + m/confidence)^e` ([estimator.go L180-L205][vpa-conf]). |

Worked timeline (all numbers [INFERENCE], consistent with the user's report). Machine: 8 cores, user's IDE indexing.

| Time | What happens |
|---|---|
| t=0 | `e2e` max=2 has a waiter for 20 s. The 5-min mean CPU is 55 % because both e2e runs are in a browser-wait phase. Mean per-run share is 4 %. 55 + 4 < 60 → "increase e2e to 3". |
| t=3 | The user accepts. The waiter starts, so 3 runs compile (each ≈ 25 % of the machine for 4 min) while the IDE indexes. |
| t≈5 | The 5-min mean passes 90 %. e2e is cooling, so `propose_decrease` picks `unit` (highest instantaneous CPU) → "decrease unit". |
| t=10 | e2e's cooldown expires; still > 90 % → "decrease e2e to 2". |
| t=20 | Compile phases end, the mean drops to 50 %, a waiter exists → "increase e2e to 3" again. |

That is F1 + F2 + F3 + F5 + F6 + F7 together.

---

### 7. Implications for tgk (ranked recommendations)

Design stance [INFERENCE]: tgk's cost asymmetry is the reverse of HPA's. Over-subscription on a laptop hurts the user right away (slow IDE, flaky e2e timeouts, swap). Under-subscription only delays queued runs. So increases need **long, sustained, symptom-based evidence**. Soft decreases need sustained evidence too. Only **hard pressure** (swap-in, memory stall, OOM) gets a fast path, like VPA's quick-OOM path ([vpa-upd]). Every suggestion should be actionable and come with its evidence ([SRE ch.6][sre-mon]).

#### R1 (highest impact). HPA-style recommendation stabilization + multiwindow evidence

*Rests on:* HPA stabilization ([L1259-L1314][hpa-stab]), SRE multiwindow 1/12 rule ([§6][sre-mw]), Borgmon "≥ 2 cycles" ([ch.10][sre-pa]).

Every 30 s tick, compute a **raw desired max** per group (`max−1`, `max`, or `max+1`) from the evidence in R2–R4 and **store it with a timestamp even when nothing is shown**. Act on:
- **Up**: `upRec = min(raw over last W_up)`. Suggest `max+1` only if `upRec > max`, i.e. *every* tick in `W_up` wanted more. Proposed `W_up = 30 min`.
- **Soft down**: `downRec = max(raw over last W_down)`. Suggest only if `downRec < max`. Proposed `W_down = 10 min` (HPA's default is 5 min; tgk runs are longer).
- **Hard down** (R5): `W_hard = 60 s` (= 2 ticks, Borgmon-style).
- Evidence metrics themselves use **two windows** with the 1/12 guideline: long 60 min, short 5 min. The long window gives precision; the short window confirms the condition still holds and gives fast reset.

#### R2. Enforce the "no-flip" invariant using peak-sized steps (dead band ≥ one step)

*Rests on:* HPA's direction-flip rule ([L150-L160][hpa-flip]) and tolerance band ([L56-L57][hpa-within]); VPA p90 + 15 % margin and peak aggregation ([vpa-cfg], [vpa-mem-peak]); Vegas/Åström dead band ([cl-vegas-update], [fbs]).

- Keep per-group, per-run statistics as decaying histograms (VPA-style; [INFERENCE] half-life ≈ 7 days fits weekly dev rhythms better than 24 h):
  - CPU share: p90 of the per-run **2 s samples** (not per-run means).
  - Memory: per-run **peak** RSS.
- `step_cpu = 1.15 × p90_cpu_share_per_run`, `step_mem = 1.15 × p90_peak_rss_share_per_run`.
- Up is allowed only if the **predicted post-change** state stays below the down thresholds minus a tolerance:
  `p90(sys_cpu, long) + step_cpu ≤ CPU_DOWN − tol` and `max5min_peak(mem_used, long) + step_mem ≤ MEM_DOWN − tol`.
  With `CPU_DOWN = 90`, `tol = 10` the effective up-threshold is ≤ 80 % *after* the step.
- Down (soft) is allowed only if the post-change prediction (`− step`) does **not** fall below the up-threshold. Otherwise −1 would just re-trigger +1.
- Invariant to assert in tests: `UP_THRESHOLD + step < DOWN_THRESHOLD` for every group at decision time. If it fails, emit **no** suggestion: the group is too coarse-grained for ±1 to be stable on this machine.

#### R3. Demand evidence before any increase (limit must be binding)

*Rests on:* Netflix `inflight*2 ≥ limit` / app-limited guards ([cl-aimd-upd], [cl-vegas-update], [cl-g2-update]); SRE low-traffic guidance ([sre-slo]); WindowedLimit `windowSize ≥ 10` ([cl-win-sample]).

- Track **saturated time**: seconds with `running == max && waiting > 0`. Also track **queue wait** per started run.
- Up requires **all** of:
  - (a) saturated time ≥ 20 % of the 60-min window and > 0 in the last 5 min;
  - (b) ≥ 3 distinct runs waited ≥ 30 s each in the long window;
  - (c) ≥ 5 completed runs in the group's history (confidence). Otherwise widen the margin by VPA's `(1 + 1/confidence)` factor, or skip.
- Give the user the evidence: "runs waited a total of 14 min over the last hour".

#### R4. Use queueing/harm symptoms for soft decreases; attribute before blaming

*Rests on:* Gradient2 latency-gradient (`rttTolerance = 1.5`, long EMA over 600 samples) ([cl-g2-update], [cl-ema]); PSI ([psi-a]); SRE symptom-over-cause ([sre-mon]); HPA conservative handling of unknowns ([hpa-missing]).

- **Run-duration inflation**, per group: a long baseline (EMA of run durations at `concurrency ≤ previous max`) against a short recent EMA of the last few runs at the current max. Soft-down evidence = `short/long > 1.5` (Gradient2's default tolerance) **and** high system load sustained over `W_down`. Durations of runs that failed or were kicked are excluded.
- **Linux**: CPU `some` avg60/avg300 from `/proc/pressure/cpu` as the saturation symptom instead of raw CPU %. **macOS** has no PSI, so use the run-duration gradient plus sustained CPU.
- **Attribution**:
  - `nontgk = sys_cpu − Σ attributed tgk cpu`. If the non-tgk share dominates the overload (e.g. > 50 % of used CPU), do **not** blame a tgk group. Show at most an informational "machine busy from non-tgk work" note.
  - Choose a soft-down target only among groups **at their max** (−1 must take effect), ranked by attributed p90 share × running.
  - Docker caveat: container CPU is outside the run's process tree [INFERENCE], so attributed shares are lower bounds. Prefer stall/latency symptoms over attribution where possible.

#### R5. Fast path only for hard pressure (VPA quick-OOM analogue)

*Rests on:* VPA OOM bump & quick-OOM eviction ([vpa-oom], [vpa-upd-cfg]); PSI full = thrashing ([psi-a]).

- Hard pressure = any of:
  - **swap-in rate** sustained (not swap-used level);
  - Linux PSI `memory full avg10 > 0` for 2 consecutive ticks;
  - macOS `kern.memorystatus_vm_pressure_level` at Warning/Critical ([XNU L1904-L1905][xnu-pressure]);
  - a tgk run killed by the OOM killer.
- Target: the group with the largest `running × p90 peak RSS`, at max. This is the only path allowed to bypass `W_up`/dwell, and it is still subject to R6 memory.

#### R6. Direction-aware dwell after acceptance; reset windows at the change

*Rests on:* VPA 12 h lifetime + 10 % min change ([vpa-upd]); HPA CPU initialization period 5 min ([hpa-group]); HPA per-period rate policies ([hpa-uplimit]).

- On **accept**, record `changed_at` and `direction`.
- Exclude samples before `changed_at + settle` from that group's evidence windows, with `settle = max(15 min, 2 × p50 run duration)`. This is the analogue of HPA ignoring CPU in the initialization period.
- Opposite-direction **soft** suggestions for that group are blocked for `D_rev = 2 h` [INFERENCE: one work session]. Same-direction repeats are blocked until settle has passed *and* R1–R3 hold again (one step per 2 h, like an HPA Pods-1 policy).
- Make the cooldown **per group per direction, measured from acceptance/dismissal** rather than creation.
- **Global** rate limit: at most one pending suggestion and one new suggestion per 15 min across all groups. When several groups qualify for +1, propose only the one with the most saturated time. After acceptance, re-evaluate the others against the reduced headroom (fixes F8's double-counting).

#### R7. Decision memory with flap damping (RFC 2439)

*Rests on:* RFC 2439 §2.2/§4.2/§4.3/§4.5 and RFC 7196 §3/§6 ([rfc2439-43], [rfc7196-6]).

- **Dismissal = user veto**, stored per `(group, direction, to)`. Do not re-suggest the same `to` until one of these holds:
  - the evidence that justified it has grown by ≥ 50 % (e.g. saturated time 20 % → ≥ 30 %, or duration ratio 1.5 → ≥ 1.75);
  - 24 h have passed;
  - the user changes `max` manually.

  A second dismissal of the same suggestion doubles the hold (cap 7 days).
- **Flap penalty**, per group:
  - Add 1000 whenever a suggestion is in the opposite direction to the last accepted change within 24 h (a reversal).
  - Add 500 when an accepted change is manually undone by the user.
  - Decay with half-life **1 h**. RFC 2439: ≫ the flap period, and the user saw ~10–20 min flaps.
  - **Suppress** soft suggestions for the group at ≥ 2000 (two reversals); **reuse** at ≤ 750; `T-hold` cap 6 h. The ceiling then follows from §4.5: ceiling = reuse × 2^(T-hold/half-life) [INFERENCE].
  - While suppressed, show nothing. Optionally show a single "tgk can't find a stable setting for group X; current max kept" notice, so the user gets one message instead of a flip-flop.
- **Shadow mode** (RFC 7196's "Calculate But Do Not Damp"): log the would-be suggestions with their evidence to the audit log, to tune thresholds without nagging.

#### R8. Make each suggestion actionable and explained

*Rests on:* SRE ch.6 ([sre-mon]), SRE reset-time criterion ([sre-slo]).

- The text carries the symptom evidence and the predicted effect, e.g. "e2e: runs waited 14 min in the last hour; with 3 at once we predict CPU p90 ≈ 72 % (limit 80 %)".
- Expire a pending suggestion when its evidence no longer holds in the short window (fast reset). Expiry counts as neither accept nor dismiss.

#### Proposed defaults (starting point; all [INFERENCE] tunables)

| Parameter | Value | Anchored on |
|---|---|---|
| Sample / eval interval | 2 s / 30 s | existing |
| Long / short evidence windows | 60 min / 5 min | SRE 1/12 rule |
| `W_up` (all ticks must agree) | 30 min | HPA up-window concept |
| `W_down` soft | 10 min | HPA 300 s default, scaled to run length |
| `W_hard` | 60 s (2 ticks) | Borgmon ≥ 2 cycles; PSI window semantics |
| CPU down threshold / tolerance | 90 % / 10 pts → post-step up-cap 80 % | HPA tolerance 0.1 |
| Memory down threshold / tolerance (Linux MemAvailable-based) | 85 % / 5 pts | — |
| Per-run step sizing | p90 CPU share × 1.15; p90 peak RSS × 1.15 | VPA target p90, margin 0.15 |
| Demand evidence | saturated ≥ 20 % of 60 min, ≥ 3 runs waited ≥ 30 s | Netflix binding-limit guard; SRE low traffic |
| Min history | ≥ 5 completed runs, else margin × (1 + 1/confidence) | VPA confidence |
| Duration inflation (soft down) | short/long ≥ 1.5 | Gradient2 rttTolerance 1.5 |
| Settle after accept | max(15 min, 2 × p50 run duration) | HPA CPU init period, WindowedLimit 2× RTT |
| Reverse-direction block | 2 h | VPA lifetime dwell (scaled) |
| Flap penalty / half-life / suppress / reuse / T-hold | 1000 per reversal / 1 h / 2000 / 750 / 6 h | RFC 2439, RFC 7196 Table 1 |
| Dismissal hold | until evidence +50 % or 24 h (×2 on repeat, cap 7 d) | RFC 2439 memory principle |

#### Pitfalls and limits (Linux vs macOS)

- **Memory "used %" means different things.**
  - Linux (sysinfo 0.40.5): `used = mem_total − mem_available` ([linux/system.rs L294-L296][sysinfo-linux]), where MemAvailable is the kernel's "estimate of how much memory is available for starting new applications, without swapping" ([proc.rst L1076-L1083][proc-memavail]). That is a reasonable pressure proxy.
  - macOS (sysinfo 0.40.5): `used = internal − purgeable + wired + compressor` ([apple/system.rs L195-L206][sysinfo-apple]). [INFERENCE] macOS keeps compressed memory, which counts as used, without being under pressure, so "used % > 85" there is a weak signal. Prefer `kern.memorystatus_vm_pressure_level` ([XNU][xnu-pressure]).
- **Swap.** [INFERENCE] The swap-used *level* is sticky on both OSes: pages stay swapped out after pressure passes, and macOS swapfiles grow and shrink dynamically. "Swap grew 64 MiB in 5 min" fires on benign page-out. Use swap-**in** rate (Linux `/proc/vmstat` `pswpin`; macOS `vm_stat` swapins) or PSI/pressure level. (SaturationSignals is covering exact counters.)
- **PSI is Linux-only** (and needs `CONFIG_PSI`). macOS needs the run-duration gradient plus the pressure level. The two code paths will behave differently, so test thresholds per OS.
- **Docker attribution.** [INFERENCE] On Linux, container processes are children of `containerd-shim`, not of the tgk run's tree. On macOS, Docker Desktop runs containers inside a VM process. Either way container CPU/RSS shows in system totals but not in the run's tree, so "non-tgk load" is overestimated and per-run shares are underestimated. Symptom-based signals (duration inflation, PSI) avoid this bias.
- **Small integers.** With `max ∈ {1..4}` a ±1 step is 25–100 %, so HPA's ratio formula and Vegas's `alpha/beta` bands don't carry over literally. R2's step-aware invariant is the adaptation. For groups where one run uses > ~20 % of the machine, there may be **no** stable ±1 setting; the right behavior is to stay quiet (R7's single notice).
- **Non-stationarity.** The user's own work (IDE, builds) is the dominant disturbance and follows a daily rhythm. Decaying histograms let old behavior fade (VPA's half-life), but the half-life must be longer than the flap period and shorter than workload drift (≈ days) [INFERENCE].
- **The VPA/HPA defaults were tuned for clusters**, with many pods and 15–60 s metrics. They transfer as *structure* (stabilization window, tolerance band, percentile + margin, confidence, dwell), not as numbers. The proposed values above are starting points for shadow-mode tuning (R7).

---

### Sources

[hpa-within]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/replica_calculator.go#L56-L57
[hpa-ceil]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/replica_calculator.go#L110-L118
[hpa-missing]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/replica_calculator.go#L121-L142
[hpa-flip]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/replica_calculator.go#L150-L160
[hpa-group]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/replica_calculator.go#L419-L462
[hpa-const]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L64-L65
[hpa-invalid]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L392-L421
[hpa-init]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L807-L808
[hpa-stab-legacy]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L1085-L1107
[hpa-norm]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L1146-L1170
[hpa-period]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L1182-L1193
[hpa-stab]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L1259-L1314
[hpa-rate]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L1319
[hpa-uplimit]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L1436-L1462
[hpa-downlimit]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L1465
[hpa-tolfn]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/horizontal.go#L1577-L1591
[hpa-ctrl-defaults]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/controller/podautoscaler/config/v1alpha1/defaults.go#L41-L53
[hpa-api-defaults]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/apis/autoscaling/v2/defaults.go#L27-L64
[hpa-types]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/staging/src/k8s.io/api/autoscaling/v2/types.go#L196-L235
[hpa-gate]: https://github.com/kubernetes/kubernetes/blob/v1.38.0/pkg/features/kube_features.go#L1689-L1693
[hpa-doc-alg]: https://kubernetes.io/docs/concepts/workloads/autoscaling/horizontal-pod-autoscale/#algorithm-details
[hpa-doc-flap]: https://kubernetes.io/docs/concepts/workloads/autoscaling/horizontal-pod-autoscale/#flapping
[hpa-doc-stab]: https://kubernetes.io/docs/concepts/workloads/autoscaling/horizontal-pod-autoscale/#stabilization-window
[kep4951]: https://github.com/kubernetes/enhancements/blob/master/keps/sig-autoscaling/4951-configurable-hpa-tolerance/README.md
[kep4951-yaml]: https://github.com/kubernetes/enhancements/blob/master/keps/sig-autoscaling/4951-configurable-hpa-tolerance/kep.yaml
[vpa-cfg-int]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/config/config.go#L115
[vpa-cfg]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/config/config.go#L125-L135
[vpa-agg]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/model/aggregations_config.go#L61-L106
[vpa-dh]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/util/decaying_histogram.go#L28-L120
[vpa-hist]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/util/histogram.go#L160-L180
[vpa-cpu-sample]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/model/aggregate_container_state.go#L226-L262
[vpa-mem-peak]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/model/container.go#L150-L203
[vpa-oom]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/model/container.go#L206-L229
[vpa-est]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/logic/estimator.go#L111-L170
[vpa-conf]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/logic/estimator.go#L180-L205
[vpa-rec]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/logic/recommender.go#L142-L178
[vpa-rec-min]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/logic/recommender.go#L85-L100
[vpa-upd]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/updater/priority/update_priority_calculator.go#L130-L148
[vpa-prio]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/updater/priority/priority_processor.go#L70-L77
[vpa-upd-cfg]: https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/updater/config/config.go#L77-L79
[cl-readme]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/README.md
[cl-aimd]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/AIMDLimit.java#L33-L59
[cl-aimd-upd]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/AIMDLimit.java#L101-L112
[cl-vegas]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/VegasLimit.java#L32-L41
[cl-vegas-def]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/VegasLimit.java#L48-L58
[cl-vegas-probe]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/VegasLimit.java#L244-L246
[cl-vegas-update]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/VegasLimit.java#L249-L319
[vegas-update]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/VegasLimit.java#L288
[cl-log10]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/functions/Log10RootIntFunction.java#L17
[cl-g2]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/Gradient2Limit.java#L32-L70
[cl-g2-def]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/Gradient2Limit.java#L75-L83
[cl-g2-update]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/Gradient2Limit.java#L270-L322
[g2-update]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/Gradient2Limit.java#L298
[cl-ema]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/measurement/ExpAvgMeasurement.java#L35-L48
[cl-win]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/WindowedLimit.java#L30-L48
[cl-win-sample]: https://github.com/Netflix/concurrency-limits/blob/78a74b9878d38c4c048b0304ce12a162ab7b7222/concurrency-limits-core/src/main/java/com/netflix/concurrency/limits/limit/WindowedLimit.java#L132-L168
[rfc5681]: https://www.rfc-editor.org/rfc/rfc5681#section-3.1
[vegas-paper]: https://www.cs.princeton.edu/courses/archive/fall06/cos561/papers/vegas.pdf
[fbs]: https://www.cds.caltech.edu/~murray/books/AM08/pdf/fbs-public_24Jul2020.pdf
[psi-a]: https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst#L40-L62
[psi-b]: https://github.com/torvalds/linux/blob/v6.12/Documentation/accounting/psi.rst#L96-L116
[proc-memavail]: https://github.com/torvalds/linux/blob/v6.12/Documentation/filesystems/proc.rst#L1076-L1083
[xnu-pressure]: https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_memorystatus_notify.c#L1904-L1905
[sysinfo-linux]: https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/linux/system.rs#L294-L296
[sysinfo-apple]: https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/unix/apple/system.rs#L195-L206
[rfc2439-22]: https://www.rfc-editor.org/rfc/rfc2439#section-2.2
[rfc2439-4]: https://www.rfc-editor.org/rfc/rfc2439#section-4
[rfc2439-42]: https://www.rfc-editor.org/rfc/rfc2439#section-4.2
[rfc2439-43]: https://www.rfc-editor.org/rfc/rfc2439#section-4.3
[rfc2439-45]: https://www.rfc-editor.org/rfc/rfc2439#section-4.5
[rfc7196-3]: https://www.rfc-editor.org/rfc/rfc7196#section-3
[rfc7196-6]: https://www.rfc-editor.org/rfc/rfc7196#section-6
[sre-mon]: https://sre.google/sre-book/monitoring-distributed-systems/
[sre-pa]: https://sre.google/sre-book/practical-alerting/#alerting
[sre-slo]: https://sre.google/workbook/alerting-on-slos/
[sre-dur]: https://sre.google/workbook/alerting-on-slos/#3-incrementing-alert-duration
[sre-burn]: https://sre.google/workbook/alerting-on-slos/#4-alert-on-burn-rate
[sre-mw]: https://sre.google/workbook/alerting-on-slos/#6-multiwindow-multi-burn-rate-alerts
[tgk-mod]: ../src/server/mod.rs
[tgk-rec]: ../src/server/state.rs
[tgk-eval]: ../src/server/state.rs
[tgk-dec]: ../src/server/state.rs
[tgk-inc]: ../src/server/state.rs
[tgk-cool]: ../src/server/state.rs
[tgk-acc]: ../src/server/state.rs
[tgk-avg]: ../src/server/state.rs
[tgk-db]: ../src/server/db.rs

tgk code references are to the working tree at `/home/heynemann/src/tgk-rs`:
- `src/server/state.rs`:
  - L26-L29 constants;
  - L117-L119 `avg_cpu`;
  - L757-L781 accept/dismiss;
  - L849-L882 `record_sample`;
  - L884-L895 `machine_share_per_run`;
  - L897-L902 `suggestion_cooling`;
  - L904-L940 `evaluate_suggestions`;
  - L943-L966 `propose_decrease`;
  - L969-L986 `propose_increases`.
- `src/server/db.rs` L269-L285 (history averages).
- `src/server/mod.rs` L170, L185 (evaluation and sampling loops).

---

## Appendix C: Capacity models for recommending tgk group limits

_Section references (§n) in this appendix point to its own sections._

Scope: how to recommend a per-group concurrency limit (`max`) from tgk's own run history, so that suggestions are stable and actually raise useful throughput. The report covers queueing laws (Little, USL), how build and test tools size their parallelism, resource-aware admission (Bazel, Buck2, Kubernetes, VPA), and the OS signals available on Linux and macOS. It ends with a concrete model for tgk.

Convention: every factual statement carries an inline link to its primary source. Code links are pinned to a tag or commit with line anchors. Statements marked **[INFERENCE]** are my own reasoning about how the facts apply to tgk.

Source pins used throughout: GNU make `4.4.1`, Ninja `v1.13.2`, Bazel `9.4.0` (and `7.4.0` for the removed flags), Buck2 commit `266ec2b3`, Gradle `v9.9.4`, Cargo `0.101.0`, Jest `v30.5.2`, Playwright `v1.66.1`, pytest-xdist `v3.9.0`, Nix `2.36.1`, Linux `v6.18`, XNU `xnu-12377.121.6`, VPA `vertical-pod-autoscaler-1.8.1`, systemd `v258`, R `usl` `3.1.1`, SciPy `v1.18.1`, statsmodels `v0.15.0`.

---

### TL;DR

1. **Little's Law is an exact identity over any finite window.** It needs no stationarity and no queue discipline ([Little 2011, Thm LL.2](https://doi.org/10.1287/opre.1110.0940)). This means tgk can compute, retroactively and exactly, the average in-group and machine-wide concurrency that each historical run experienced, from `started_ms` and `ended_ms` alone.
2. **The USL ties slowdown to throughput.** Its normalized throughput is $C(N)=N/(1+\sigma(N-1)+\kappa N(N-1))$, which peaks at $N^*=\sqrt{(1-\sigma)/\kappa}$ ([Gunther, arXiv:0808.1431 eqs. 5–6](https://arxiv.org/abs/0808.1431)). Combined with Little's Law for a saturated group, this gives **run-duration slowdown $W(N)/W(1) = 1+\sigma(N-1)+\kappa N(N-1)$**, which is linear in σ and κ **[INFERENCE: algebra in §2.3]**. But Gunther asks for at least half a dozen load levels near steady state ([perfdynamics §2.1, §2.5](http://www.perfdynamics.com/Manifesto/USLscalability.html#tth_sEc2.1)). tgk groups usually have `max` ≤ 4, so a full USL fit is rarely possible. The robust workhorse should be a **local test: Theil–Sen slope of log-duration vs. experienced concurrency, with Sen's confidence interval**.
3. **Every mainstream tool sizes parallelism from a static CPU count.** Ninja uses nproc+2. Gradle and Cargo use available processors. Jest uses cores−1. Playwright uses 50%. xdist uses physical cores. Nix uses `max-jobs=1` and all cores per build. Only three tools adapt:
   - make and ninja use load average;
   - Bazel admits actions while estimated CPU and RAM fit a budget (CPU = host CPUs, RAM = 0.67 × host RAM);
   - Buck2 suspends and wakes actions from cgroup memory **PSI**, with explicit hysteresis (enter when the 5 s average is above 10%, leave when the 5 s and 30 s averages are both below 5%, wake at most once every 3 s).
4. **Why tgk flaps today [INFERENCE].** Increases and decreases are both driven by one 5-minute system-CPU window with thresholds only 30 points apart (60/90). Bursty compile-then-wait runs and Docker CPU that is not attributed to the run make that window noisy. The cooldown is symmetric and nothing records the evidence behind a suggestion, so the next noisy window can point the other way.
5. **What to change.** Make suggestions **run-outcome-driven**, not window-driven:
   - add per-run fields: experienced concurrency integrals, PSI or pressure deltas, limit at start, job key;
   - recommend increases only when waiting is real (Little: wait-hours per day), the local throughput gain is confidently ≥ 10%, and a Bazel/VPA-style memory envelope allows it;
   - recommend decreases on safety evidence (memory full-PSI, swap, OOM) or confident retrograde throughput or failure-rate growth;
   - add direction locks, evidence-gated re-suggestion and "trial then verdict" for increases.

---

### 1. Little's Law

#### 1.1 Facts

- **Statement.** "Under steady state conditions, the average number of items in a queuing system equals the average rate at which items arrive multiplied by the average time that an item spends in the system": $L=\lambda W$ ([Little & Graves 2008, ch. 5, p. 82](https://doi.org/10.1007/978-0-387-73699-0_5)).
- **Finite-window, sample-path form (Little 2011).** Observe a system over $[0,T]$. Let $n(t)$ be the number in the system, $A=\int_0^T n(t)\,dt$, and $N$ the number of arrivals. Then $L=A/T$, $\lambda=N/T$ and $W=A/N$, so $L=\lambda W$ exactly. This is Theorem LL.1, for a system empty at 0 and $T$ ([Little 2011, §2.1.2](https://doi.org/10.1287/opre.1110.0940); text read from the [INFORMS PDF via archive.org](http://web.archive.org/web/2016id_/https://www.informs.org/content/download/255808/2414681/file/little_paper.pdf), pp. 537–538).
  - Theorem LL.2 drops the empty-at-ends restriction by counting $S(T)$, the items present at 0 plus arrivals: $L=A/T$, $\lambda=S(T)/T$, $W=A/S(T)$ ([Little 2011, §2.2.2](https://doi.org/10.1287/opre.1110.0940), p. 539).
  - "LL.1 holds under nonstationary conditions" and "independent of queue discipline". The determinism "is after the fact … we are in the measurement business, not the forecasting business" (same, p. 538).
- **Why it holds.** The area $A$ is used twice. "An item in queue is also waiting" (same, §2.1.3).
- **History.** The original proof is Little 1961, "A Proof for the Queuing Formula: L = λW", *Operations Research* 9(3):383–387 ([doi:10.1287/opre.9.3.383](https://doi.org/10.1287/opre.9.3.383)). It is cited here as referenced in Little 2011; I did not read the 1961 PDF itself.

#### 1.2 Applicability to tgk [INFERENCE]

- **Exact experienced concurrency per run.** The "system" can be the set of *running* runs of group *g*. Then $n_g(t)$ is the number running, and for run *i*:

  $$\bar k_{g,i}=\frac{1}{d_i}\int_{s_i}^{e_i} n_g(t)\,dt$$

  This is the area method of LL.1/LL.2 restricted to the run's own interval. Two ways to get it:
  - **Live:** keep a cumulative integral $A_g(t)$ per group and one machine-wide, like PSI's `total` counter. Snapshot it at start, subtract at finish. This is O(1) per run.
  - **Backfill:** sweep the existing `history` intervals. The existing 30-day history (`server.retention` = 30 days, `src/server/state.rs:23`) is enough to bootstrap the estimator on day one. Include *every* row with a `started_ms`, including `lost`, `cancelled` and `kicked` runs, because they occupied a slot.
- **Waiting is the demand signal.** Apply LL to the *queue* of group *g*: $L_q=\lambda W_q$. Then $\lambda_{day}\cdot \overline{W_q}$ is the wait-hours per day that extra slots could recover. If it is small, no increase can be worth much, whatever the CPU says. tgk already stores `enqueued_ms` and `started_ms`, so this needs no new data.
- **Saturated throughput.** When the group always has waiters over a window, its running count stays near the limit *m*. LL then gives throughput $X(m)=m/W(m)$. This is the bridge to the USL in §2.3.
- **Check for bad data.** Over any window, $\lambda\cdot\bar W$ must equal the time-average running count. A mismatch means clock or suspend artefacts, for example a laptop sleeping mid-run. That is a cheap sanity check on the data.

---

### 2. Universal Scalability Law (USL)

#### 2.1 Facts

- **Model.** The relative capacity is

  $$C_p(\sigma,\kappa)=\frac{p}{1+\sigma(p-1)+\kappa p(p-1)}$$

  and it has a maximum at $p^*=\sqrt{(1-\sigma)/\kappa}$ ([Gunther, arXiv:0808.1431v2, eqs. 5–6](https://arxiv.org/abs/0808.1431)).
  - σ is contention or serialization; κ is coherency, "pairwise exchange" (same, §2.3, Table 1).
  - Beyond $p^*$ throughput is "retrograde" (same, §2.3).
  - $C_p=X(p)/X(1)$ is the relative capacity, which is identical to speedup $T_1/T_p$ (same, Def. 2 and Lemma 1).
- **Queueing basis.**
  - With a machine-repairman (closed) model and Little's Law, $R(p)=p/X(p)-Z$ and $X(p)=p/(R(p)+Z)$ ([arXiv:0808.1431 eqs. 7–8](https://arxiv.org/abs/0808.1431)).
  - The USL is the synchronous throughput bound with a state-dependent service time $R(p)=pS+cp(p-1)S$, giving $\kappa=c\sigma$ (eqs. 19–22, Thm. 2).
  - Example (c) of state-dependence is virtual memory thrashing, which "causes the system to 'thrash' such that the throughput become retrograde" (§3.3).
  - The latency form is $T_p=T_1/p+\sigma T_1\frac{p-1}{p}+\kappa\binom{p}{2}$ (eq. 26).
- **Three-parameter form used for regression.** $X(N)=\gamma N/(1+\alpha(N-1)+\beta N(N-1))$, where γ = X(1) is estimated in the same regression, and $N_{max}=\sqrt{(1-\alpha)/\beta}$ ([Gunther, "How to Quantify Scalability" §1.1](http://www.perfdynamics.com/Manifesto/USLscalability.html)).
- **Gunther's data requirements.**
  - "a sparse set of load measurements—at least **half a dozen** data points" ([§2.1](http://www.perfdynamics.com/Manifesto/USLscalability.html#tth_sEc2.1)).
  - Production data should come from windows "with as few large-transient effects as possible, i.e., close to steady state". Mixed workloads are "a current area of research" ([§2.5](http://www.perfdynamics.com/Manifesto/USLscalability.html#tth_sEc2.5)).
  - "The objective … is NOT to produce a curve that passes through every data point" (§1.2).
- **Reference fitting implementation** (R `usl` package, recommended on Gunther's page §3.3):
  - Nonlinear least squares `nls(y ~ (gamma*x)/(1 + alpha*(x-1) + beta*x*(x-1)), algorithm="port")`.
  - Starts: `gamma = max(y/x)`, `alpha = 0.01`, `beta = 0.0001`.
  - Bounds: `alpha ∈ [0,1]`, `beta ∈ [0,1]`, `gamma ≥ 0` ([usl.R L44–61](https://github.com/smoeding/usl/blob/3.1.1/R/usl.R#L44-L61)).
  - Peak `Nmax = sqrt((1 - alpha)/beta)`; "optimal" load `Nopt = abs(1/alpha)` ([usl.R L284–294](https://github.com/smoeding/usl/blob/3.1.1/R/usl.R#L284-L294)).

#### 2.2 Fitting with few data points [INFERENCE except where cited]

Note that $p/C_p - 1 = \sigma(p-1) + \kappa p(p-1)$. With $x=p-1$:

$$y \equiv \frac{p}{C_p}-1 = (\sigma+\kappa)\,x + \kappa\,x^2$$

This is a quadratic through the origin: fit $y=ax^2+bx$, then $\kappa=a$ and $\sigma=b-a$. This linearization is why Gunther's spreadsheet needs "an inversion transformation … because Excel cannot fit a rational function" ([perfdynamics §3.1](http://www.perfdynamics.com/Manifesto/USLscalability.html#tth_sEc3.1)).

Practical rules:

- **Constrain the fit.** Use σ∈[0,1] and κ≥0, as the R package does. With 2–3 levels, solve the 2×2 normal equations. If σ<0 refit with σ=0; if κ<0 refit with κ=0 (Amdahl).
- **Two levels (k = 1, 2).** Only one of σ or κ is identifiable. Fit Amdahl (κ = 0); its optimistic extrapolation has no peak, so pair it with other evidence (§7.4).
- **Fewer than 6 distinct levels.** Do not report $N^*$ as a recommendation. Use the local test in §2.4.

#### 2.3 USL on run *durations* (what tgk can observe) [INFERENCE]

tgk observes durations, not throughput. For a group held saturated at concurrency *N* (always waiters), Little gives $X(N)=N/W(N)$. So

$$C(N)=\frac{X(N)}{X(1)}=\frac{N\,W(1)}{W(N)}\quad\Longrightarrow\quad \frac{W(N)}{W(1)} = 1+\sigma(N-1)+\kappa N(N-1).$$

Consequences:

- **The slowdown ratio is linear in (σ, κ).** Regress $r_i-1$ on $(\bar k_i-1)$ and $\bar k_i(\bar k_i-1)$ with no intercept, where $r_i=d_i/\hat d_{job}(1)$ and $\bar k_i$ is the time-averaged in-group concurrency the run experienced. Weighted least squares, by count per concurrency bin, with the bounds above is enough.
- **Throughput gain is a direct test.** Adding a slot pays only if $\frac{m+1}{m}\cdot\frac{W(m)}{W(m+1)} > 1$: concurrency must grow faster than per-run slowdown. Equivalently, retrograde starts where the slowdown ratio between adjacent levels exceeds $(m+1)/m$.
- **Unsaturated periods still work.** The USL premise (closed system, N always busy) is only approximated. Using *experienced* $\bar k_i$ per run, rather than the configured limit, is what makes data from unsaturated periods usable.

#### 2.4 Data requirements, confounders, robust alternatives

**Data requirements [INFERENCE].**

| Need | Why |
|---|---|
| Per-run duration and experienced $\bar k_g$, $\bar k_{all}$ | The x-variable must be what the run saw, not the configured max |
| A per-run job key `(grp, normalized command, cwd)` | Different commands in one group have different base durations |
| ≥ 2 concurrency levels with ≥ 5 runs each (local test); ≥ 6 levels with ≥ 3 runs each (USL) | Gunther's half-dozen rule; minimal support for a median |
| Outcome (ok, failed, timeout, lost) | Failures shorten durations (fail-fast) and are a contention signal of their own |
| A machine-pressure covariate per run (PSI on Linux; pressure level and CPU busy on macOS) | Separates in-group contention from the user's IDE or other groups |

**Confounders and mitigations [INFERENCE].**

- **Mixed commands in a group.**
  - Problem: e2e suites, smoke subsets and single specs share a group, so raw durations are useless.
  - Mitigation: work in log space with a per-job baseline, $y_i=\ln d_i-\operatorname{median}_{j(i)}\ln d$. Use only jobs with ≥ 3 runs.
- **Cache warmth.**
  - Problem: first builds after a dependency or branch change are slow. Tests after a warm compile are fast. The first run after an idle period may pull Docker images.
  - Mitigation: medians and Theil–Sen tolerate a minority of outliers. Optionally flag "first run of this job key in N hours" and exclude it.
- **Other groups and the user's own work.**
  - Problem: these raise $\bar k_{all}$ or CPU pressure independently of $\bar k_g$.
  - Mitigation: stratify, keeping runs whose other-load covariate is at or below its 75th percentile. Also fit the slope vs. $\bar k_{all}-\bar k_g$. If that slope dominates, the bottleneck is machine-wide, so the suggestion should go to the machine budget or a different group, not this one.
- **Endogeneity.**
  - Problem: high $\bar k_g$ happens when many runs are queued, which correlates with "big change" moments whose runs are longer anyway.
  - Mitigation: job normalization removes part of it. The trial-and-verdict protocol (§7.6) is the clean fix.
- **Right-censoring.**
  - Problem: `runtime_timeout` kills cut durations short.
  - Mitigation: a median is unaffected by censoring above it while fewer than 50% of runs are censored. Treat timeouts as `≥ limit`, not as short runs.
- **Laptop suspend and thermal throttling.**
  - Problem: these inflate wall-clock durations, and tgk uses wall-clock `now_ms`.
  - Mitigation: robust estimators, plus the Little consistency check in §1.2.

**Robust alternatives to a full USL fit.**

- **Theil–Sen slope with Sen's CI.**
  - The slope is the median of pairwise slopes over pairs with Δx > 0 ([SciPy `_theilslopes` L1302–1309](https://github.com/scipy/scipy/blob/v1.18.1/scipy/stats/_mstats_basic.py#L1302-L1309)).
  - CI, from Sen (1968) eq. 2.6 as implemented in SciPy ([L1325–1333](https://github.com/scipy/scipy/blob/v1.18.1/scipy/stats/_mstats_basic.py#L1325-L1333)):
    - $\sigma^2=\tfrac{1}{18}\big[n(n-1)(2n+5)-\sum_{x\text{-ties}}t(t-1)(2t+5)-\sum_{y\text{-ties}}t(t-1)(2t+5)\big]$
    - $R_u=\operatorname{round}((N_s - z\sigma)/2)$ and $R_l=\operatorname{round}((N_s+z\sigma)/2)-1$, with $z=\Phi^{-1}(\alpha/2)$ and $N_s$ the number of slopes.
    - The CI is `slopes[R_l], slopes[R_u]`.
  - Cost is O(n²) slopes: trivial for a few hundred runs.
- **Median at k vs k−1.** Compare medians of the job-normalized $y$ in bands $\bar k\in[k-0.5,k+0.5)$. This is the same decision as Theil–Sen when only two bands exist. Theil–Sen supplies the CI for free.
- **Throughput per hour in saturated windows.** Count completions per hour over hours where the group had waiters for the whole hour. By LL this is $X(m)$ directly. Natural experiments come from limit changes recorded in the `audit` table. The comparison across limits is confounded by time [INFERENCE].
- **Failure rate per band.** Use a Wilson score interval:
  - centre $=(\hat p + z^2/2n)/(1+z^2/n)$
  - half-width $=z\sqrt{\hat p(1-\hat p)/n + z^2/4n^2}/(1+z^2/n)$

  This follows the [statsmodels `proportion_confint` "wilson" branch, L288–296](https://github.com/statsmodels/statsmodels/blob/v0.15.0/statsmodels/stats/proportion.py#L288-L296). The docs note that most non-exact methods have "average coverage equal to 1-alpha" ([docs](https://www.statsmodels.org/stable/generated/statsmodels.stats.proportion.proportion_confint.html)).

---

### 3. How build and test tools choose and limit parallelism

#### 3.1 Defaults, from source

| Tool | Default | Source |
|---|---|---|
| GNU make | 1 job slot (`-j` absent); no load limit | [manual §5.4](https://www.gnu.org/software/make/manual/html_node/Parallel.html): "The default number of job slots is one … By default, there is no load limit." |
| Ninja | `GetProcessorCount()` → 0/1 CPUs: **2**; 2 CPUs: **3**; else **nproc+2** | [ninja.cc L254–264](https://github.com/ninja-build/ninja/blob/v1.13.2/src/ninja.cc#L254-L264) |
| Bazel ≥ 8/9 | CPU = `HOST_CPUS` (`Runtime.availableProcessors()`); RAM = **0.67 × host RAM** | [ExecutionOptions.java L359–365](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/exec/ExecutionOptions.java#L359-L365), [LocalHostResource.java L23–36](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/actions/LocalHostResource.java#L23-L36) |
| Bazel 7 (deprecated flags) | `--local_cpu_resources=HOST_CPUS`, `--local_ram_resources=HOST_RAM*.67` | [7.4.0 ExecutionOptions.java L295–320](https://github.com/bazelbuild/bazel/blob/7.4.0/src/main/java/com/google/devtools/build/lib/exec/ExecutionOptions.java#L295-L320) |
| Bazel tests | `--local_test_jobs=auto` → 0 → "local resources will limit the number of local test jobs" | [ExecutionOptions.java L391–405, L624–629](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/exec/ExecutionOptions.java#L391-L405) |
| Gradle | `org.gradle.workers.max` = `Runtime.getRuntime().availableProcessors()` | [DefaultParallelismConfiguration.java L85–87](https://github.com/gradle/gradle/blob/v9.9.4/platforms/core-runtime/start-parameter/src/main/java/org/gradle/internal/concurrent/DefaultParallelismConfiguration.java#L85-L87), [ParallelismBuildOptions.java L61–63](https://github.com/gradle/gradle/blob/v9.9.4/subprojects/core/src/main/java/org/gradle/initialization/ParallelismBuildOptions.java#L61-L63) |
| Cargo | `jobs` = `std::thread::available_parallelism()`; negative `-j` means `max(1, nproc + j)` | [build_config.rs L55–59, L86–91](https://github.com/rust-lang/cargo/blob/0.101.0/src/compiler/build_config.rs#L55-L91) |
| Jest | `max(1, numCpus − 1)`; watch mode `max(1, floor(numCpus/2))`; `numCpus = os.availableParallelism()` | [getMaxWorkers.ts L24–31](https://github.com/jestjs/jest/blob/v30.5.2/packages/jest-config/src/getMaxWorkers.ts#L24-L31) |
| Playwright | `workers` default `'50%'` → `max(1, floor(os.cpus().length × 0.5))` | [config.ts L113, L243–252](https://github.com/microsoft/playwright/blob/v1.66.1/packages/playwright/src/common/config.ts#L243-L252) |
| pytest-xdist `-n auto` | First non-null of: `PYTEST_XDIST_AUTO_NUM_WORKERS`, `-X cpu_count`, `os.process_cpu_count()` (only for `logical`), `psutil.cpu_count(logical=False)` (physical cores for `auto`), `sched_getaffinity`, `os.cpu_count()` | [plugin.py L82–92, L120–133](https://github.com/pytest-dev/pytest-xdist/blob/v3.9.0/src/xdist/plugin.py#L82-L133) |
| Nix | `max-jobs = 1` ("`auto` causes Nix to use the number of CPUs"); `cores = 0` → all cores via `NIX_BUILD_CORES` per job | [worker-settings.hh L56–74](https://github.com/NixOS/nix/blob/2.36.1/src/libstore/include/nix/store/worker-settings.hh#L56-L74), [local-settings.hh L206–226](https://github.com/NixOS/nix/blob/2.36.1/src/libstore/include/nix/store/local-settings.hh#L206-L226), [globals.cc L184–193](https://github.com/NixOS/nix/blob/2.36.1/src/libstore/globals.cc#L184-L193) |

**[INFERENCE] Implications for tgk.**

- **Test runners already use the whole machine.** One `jest` run defaults to cores−1 workers. One `playwright test` run uses half the logical CPUs. One `cargo build` uses every CPU. Two concurrent tgk runs of such commands are therefore ≈2× CPU-oversubscribed before any Docker container starts.
- **CPU is rarely the binding constraint.** For such groups the useful in-group limit is often 1–2, and the decisive constraints are memory, I/O, shared ports, browsers and databases. That is why outcome-based measurement beats CPU-threshold heuristics.
- **Nix is the cleanest analogy.** It separates *jobs* (tgk's `max`) from *cores per job*. A total budget is roughly `max × cores_per_run`.

#### 3.2 GNU make `-l`: exact algorithm (4.4.1)

- **Gate.** A job is held only if `job_slots_used > 0 && load_too_high()`, so the first job always starts ([job.c L1631](https://git.savannah.gnu.org/cgit/make.git/tree/src/job.c?h=4.4.1#n1631)). The manual says: "if it is not lower than the limit given with ‘-l’, make waits until the load average goes below that limit, or until all the other jobs finish" ([manual](https://www.gnu.org/software/make/manual/html_node/Parallel.html)).
- **Linux path.** `load_too_high()` opens `/proc/loadavg` and parses the 4th field `<running>/<total>`. It returns `(double)cnt > max_load_average` ([job.c L2053–2121](https://git.savannah.gnu.org/cgit/make.git/tree/src/job.c?h=4.4.1#n2075)). On Linux, make therefore compares the **instantaneous count of running tasks**, not the 1-minute average.
- **Fallback (`getloadavg`).**
  - It uses the 1-minute load plus a backlog correction: `guess = load + LOAD_WEIGHT_A * (job_counter + last_sec)`, with `last_sec = LOAD_WEIGHT_B * job_counter` from the previous second.
  - Both weights are `0.25`. It returns `guess >= max_load_average` ([L2049–2050, L2161–2175](https://git.savannah.gnu.org/cgit/make.git/tree/src/job.c?h=4.4.1#n2049)).
  - The comment explains the weights were tuned empirically: lowering `weight_a` "resulted in significant excession of the load limit" ([L2037–2047](https://git.savannah.gnu.org/cgit/make.git/tree/src/job.c?h=4.4.1#n2037)).
  - **[INFERENCE]** That correction exists because the load average lags: jobs started in the last second are not yet in it. tgk faces the same lag with a 5-minute window.

#### 3.3 Ninja `-l`

- **Capacity rule.** `capacity = parallelism − (running + finished)`. If `max_load_average > 0`, then `capacity = min(capacity, max_load_average − GetLoadAverage())`. It is clamped at 0, and set to 1 if nothing is running, "to ensure that we make progress" ([real_command_runner.cc L58–84](https://github.com/ninja-build/ninja/blob/v1.13.2/src/real_command_runner.cc#L58-L84)).
- **Load source.** On POSIX, `GetLoadAverage()` returns `getloadavg()[0]`, the 1-minute average ([util.cc L981–989](https://github.com/ninja-build/ninja/blob/v1.13.2/src/util.cc#L981-L989)).
- **Help text.** "-l N do not start new jobs if the load average is greater than N" ([ninja.cc L243](https://github.com/ninja-build/ninja/blob/v1.13.2/src/ninja.cc#L243)).

#### 3.4 Bazel local resource scheduling

- **Budget.** `getLocalResources()` puts CPU = host CPUs and memory = `.67 * getMemoryMb()`, then overlays `--local_resources` ([ExecutionOptions.java L359–365](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/exec/ExecutionOptions.java#L359-L365)). Host values come from the JVM: total physical memory, and `availableProcessors()`, which is "aware of cgroups" ([LocalHostResource.java L23–36](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/actions/LocalHostResource.java#L23-L36)).
- **Per-action estimates.**
  - Default spawn: `DEFAULT_RESOURCE_SET = createWithRamCpu(250, 1)` (250 MB, 1 CPU) ([AbstractAction.java L78](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/actions/AbstractAction.java#L78)).
  - Tests by size: small 20 MB, medium 100 MB, large 300 MB, enormous 800 MB, each 1 CPU and 1 test slot ([TestTargetProperties.java L46–60](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/analysis/test/TestTargetProperties.java#L46-L60)).
  - Tests can declare `resources:<name>:<amount>` tags ([ExecutionOptions.java L336–357](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/exec/ExecutionOptions.java#L336-L357)).
- **Admission (`ResourceManager`).**
  - An action is admitted iff, for every resource, `used + requested × ratio ≤ available`, where `ratio = MIN_NECESSARY_RATIO` is **0.6 for CPU** and 1.0 otherwise ([ResourceManager.java L196–199, L612–643, L645–719](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/actions/ResourceManager.java#L612-L719)). The rationale: "requested resource sets use pessimistic estimations … we will actually mark whole requested amount as used".
  - **Forward progress:** "at least one thread will always be able to acquire any amount of requested resources" ([L74–77](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/actions/ResourceManager.java#L74-L77)). `allow_one_action_on_resource_unavailable` defaults to `true` ([ExecutionOptions.java L508–509](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/exec/ExecutionOptions.java#L508-L509)).
  - **Experimental load-based CPU** (`--experimental_cpu_load_scheduling`, default false): effective CPU = machine CPU load + the sum of estimates for actions started in the current 5 s window, capped at `MAX_ACTIONS_PER_CPU = 3` running actions per CPU ([L230–260, L700–715](https://github.com/bazelbuild/bazel/blob/9.4.0/src/main/java/com/google/devtools/build/lib/actions/ResourceManager.java#L230-L260)). Its documented weakness: it "cannot distinguish the load of Bazel and load of different process on the machine".

#### 3.5 Buck2 resource control (memory-pressure feedback, Linux only)

- **Scope.** Settings section `resource_control`, "Linux only". Cgroup `memory_max` and `memory_high` limits are optional. Suspension is `kill_and_retry` (default) or `cgroup_freeze` ([resource_control.rs L13–117](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/app/buck2_settings/src/resource_control.rs#L13-L117)).
- **Signal.**
  - The memory tracker ticks every **300 ms** ([memory_tracker.rs L252](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/app/buck2_resource_control/src/memory_tracker.rs#L252)).
  - Pressure is computed from the cgroup `memory.pressure` **`full` `total`** counter, as a stall-µs delta divided by elapsed time ([cgroup.rs L743–772](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/app/buck2_resource_control/src/cgroup.rs#L743-L772)).
- **Policy.** The scheduler doc says: "By default, we hold the number of running scenes constant … We may then additionally take corrective [actions] … either because we're not using our resources well enough, or because we're creating contention" ([scheduler.rs L199–207](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/app/buck2_resource_control/src/scheduler.rs#L174-L232)). Exact rules ([L457–583](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/app/buck2_resource_control/src/scheduler.rs#L457-L583)):
  - **Memory cap learning:** if the 15 s average pressure is above 10, set `estimated_memory_cap` to the 15 s average memory in use. The cap "implicitly incorporates information about what processes other than buck are doing" (L213–224, L465–477).
  - **Intent hysteresis:** Increase → Decrease when the 5 s average is above 10. Decrease → Increase only when the 30 s average is below 5 **and** the 5 s average is not above 10 (L517–540).
  - **Decrease:** never suspend the oldest running scene, which guarantees forward progress (L195–198, L618). The point of an oomd kill is forecast as `est = min((100 + p10)/2, 1.5 · p10)`, where p10 is the 10 s average, assumed to persist over a 60 s look-back against `OOMD_THRESHOLD = 60`. The youngest scenes are suspended ([forecast.rs L16–55](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/app/buck2_resource_control/src/scheduler/forecast.rs#L16-L55); scheduler.rs L45, L585–655).
  - **Increase:** at most once every 3 s. Wake if `mem_avg5s + headroom < estimated_memory_cap`. Headroom is the scene's memory when it was suspended, or, **for a never-seen scene, `min(1 GB, estimated_memory_cap / 5)`** (L657–693).
  - **Exposed "under pressure" flag:** set when the 5 s average is above 10; cleared when the 5 s and 30 s averages are both below 5 (L545–554).
  - **Daemon restart defaults:** `memory_pressure_restart_percent = 50` (full-pressure share of the last 60 s), `min_command_secs = 60`, `min_daemon_age_secs = 600`, `restart_max_actions_memory_percent = 20` ([resource_control.rs L138–184](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/app/buck2_settings/src/resource_control.rs#L138-L184)).
- **Local resource pools for tests.** Expensive per-test resources such as simulators are managed as pools by a `LocalResourceInfo` provider ([docs/rule_authors/local_resources.md](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/docs/rule_authors/local_resources.md)).
  - **[INFERENCE]** This is the right abstraction for "e2e-chrome max=2" when the real constraint is a fixed number of browsers, ports or DB instances. Such groups should not be auto-raised from CPU data at all.

---

### 4. Resource-aware admission vs. fixed counts

#### 4.1 Packing analogies

- **Kubernetes requests.** "The scheduler ensures that, for each resource type, the sum of the resource requests of the scheduled Pods is less than the capacity of the node … although actual memory or CPU resource usage on nodes is very low, the scheduler still refuses to place a Pod … This protects against a resource shortage on a node when resource usage later increases" ([k8s docs, "How Pods with resource requests are scheduled"](https://kubernetes.io/docs/concepts/configuration/manage-resources-containers/#how-pods-with-resource-requests-are-scheduled); [source L295–306](https://github.com/kubernetes/website/blob/d10165c25f39a0f549dd7a7ec09b84fd7c6dab0d/content/en/docs/concepts/configuration/manage-resources-containers.md?plain=1#L295-L306)).
  - The CPU request "typically defines a weighting".
  - The memory limit triggers the kernel OOM killer.
  - "If a container exceeds its memory request and the node … becomes short of memory overall, it is likely that the Pod … will be evicted" (same page, L308–345).
  - **[INFERENCE]** Admission should be on *requests*, meaning typical or peak demand learned from history, and never on instantaneous usage. Instantaneous usage of bursty runs is exactly what made tgk's increase rule fire during idle phases.
- **Bazel** (§3.4) is the same idea on a single host: estimated CPU and RAM per action against a 0.67 × RAM budget, with 1/0.6 ≈ 1.67× CPU overcommit.
- **Buck2** (§3.5) is the closed-loop complement. Rather than trusting estimates, it learns the effective memory cap from the moment PSI rises, and admits or wakes only below it.

#### 4.2 History-based sizing: the Kubernetes VPA recommender

A shipped, primary-source design for "recommend from history, with confidence":

- **Defaults** ([config.go L125–135](https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/config/config.go#L125-L135)):
  - `SafetyMarginFraction 0.15`
  - CPU target / lower / upper percentiles **0.9 / 0.5 / 0.95**
  - memory percentiles **0.9 / 0.5 / 0.95**
  - `ConfidenceInterval 24h`
  - minimums `25` millicores and **`250` MB**
- **Windows** ([aggregations_config.go L67–81](https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/model/aggregations_config.go#L67-L81)):
  - memory is aggregated as **peaks per 24 h interval × 8 intervals**;
  - CPU and memory histograms decay with a **24 h half-life**;
  - after an OOM kill, memory is bumped by **×1.2, at least 100 MiB**.
- **Confidence multiplier** ([estimator.go L186–205](https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/logic/estimator.go#L186-L205)):
  - `confidence = min(lifespanInDays, totalSamples / 1440)`
  - `estimate × (1 + multiplier/confidence)^exponent`
  - Upper bound uses `(1.0, +1)`: "No history: *INF … 12h: *3 … 24h: *2 … 1 week: *1.14".
  - Lower bound uses `(0.001, −2)`: "5m history: *0.6 … 30m: *0.9 … 60m: *0.95" ([recommender.go L150–178](https://github.com/kubernetes/autoscaler/blob/vertical-pod-autoscaler-1.8.1/vertical-pod-autoscaler/pkg/recommender/logic/recommender.go#L150-L178)).
- **[INFERENCE]** The same structure maps onto tgk:
  - percentile of per-run peak memory, plus a 15% margin, gives a per-run "request";
  - widen the bound when history is short;
  - bump after an OOM.

#### 4.3 Unknown or new jobs

- **Bazel:** fixed pessimistic defaults: 250 MB / 1 CPU per action, 20–800 MB per test size (§3.4).
- **Buck2:** `min(1 GB, estimated_memory_cap/5)` for a never-seen scene (§3.5).
- **VPA:** a floor of 250 MB; with no history the upper bound is ∞, meaning "do not act" (§4.2).
- **[INFERENCE] For tgk:** a group with no usable history gets
  - memory demand = `min(1 GiB, 0.2 × memory budget)`, and
  - CPU demand = the per-tool default from §3.1, where recognisable (e.g. `jest` ≈ ncpu−1, `playwright` ≈ ncpu/2, `cargo` ≈ ncpu); otherwise 1 core.

  It also gets **no throughput-based suggestions** until §7.5's sample floors are met.

#### 4.4 Linux cgroup and systemd mechanisms (enforcement and measurement)

- **systemd-oomd.**
  - `DefaultMemoryPressureLimit=60%`: "the fraction of time in a 10 second window in which all tasks in the control group were delayed".
  - `DefaultMemoryPressureDurationSec=30s`.
  - `SwapUsedLimit=90%` ([oomd.conf.xml L58–97](https://github.com/systemd/systemd/blob/v258/man/oomd.conf.xml#L58-L97)).
  - Buck2's `OOMD_THRESHOLD = 60` mirrors this.
- **`MemoryHigh=`:** "the throttling limit … processes are heavily slowed down and memory is taken away aggressively" ([systemd.resource-control.xml L376–405](https://github.com/systemd/systemd/blob/v258/man/systemd.resource-control.xml#L376-L405)). `CPUWeight=` uses the kernel default 100 (L187–199).
- **cgroup v2 per-cgroup files:**
  - `memory.peak` is the "max memory usage recorded for the cgroup and its descendants" ([cgroup-v2.rst L1445–1453](https://github.com/torvalds/linux/blob/v6.18/Documentation/admin-guide/cgroup-v2.rst#L1445-L1453));
  - `cpu.stat usage_usec` (L1145–1152);
  - `cpu.pressure`, `memory.pressure` and `io.pressure` in every cgroup ([psi.rst L178–186](https://github.com/torvalds/linux/blob/v6.18/Documentation/accounting/psi.rst#L178-L186)).
- **[INFERENCE]** Running each tgk run in its own user scope (for example `systemd-run --user --scope`) would give exact per-run CPU, peak memory and pressure for the process tree. It would *not* capture Docker containers, which live in Docker's own cgroups (`/sys/fs/cgroup/system.slice/docker-<id>.scope/` with the systemd driver on v2) ([Docker runtime metrics](https://docs.docker.com/engine/containers/runmetrics/#find-the-cgroup-for-a-given-container)).

---

### 5. OS signals tgk can use (Linux vs macOS)

#### 5.1 Linux PSI

- **Files and format.** `/proc/pressure/{cpu,memory,io}` contain `some avg10= avg60= avg300= total=` and `full …` lines.
  - "some" is "the share of time in which at least some tasks are stalled".
  - "full" is "all non-idle tasks are stalled … considered to be thrashing".
  - CPU `full` is undefined at system level (reported as zero).
  - Averages cover 10/60/300 s windows. `total` is absolute stall µs, "to allow … average trends over custom time frames" ([psi.rst L39–67](https://github.com/torvalds/linux/blob/v6.18/Documentation/accounting/psi.rst#L39-L67)).
- **Kernel constants.** `PSI_FREQ = 2*HZ+1` (2 s), `EXP_10s = 1677`, `EXP_60s = 1981`, `EXP_300s = 2034` (fixed-point `1/exp(2s/Ns)`) ([psi.c L161–164](https://github.com/torvalds/linux/blob/v6.18/kernel/sched/psi.c#L161-L164)).
- **Triggers.** Windows 500 ms – 10 s. Unprivileged windows must be multiples of 2 s. Notifications are rate-limited to one per window ([psi.rst L102–118](https://github.com/torvalds/linux/blob/v6.18/Documentation/accounting/psi.rst#L102-L118)).
- **Availability.** `CONFIG_PSI_DEFAULT_DISABLED` (default n) can require `psi=1` on the kernel command line ([init/Kconfig L709–716](https://github.com/torvalds/linux/blob/v6.18/init/Kconfig#L709-L716); [psi.c L149–158](https://github.com/torvalds/linux/blob/v6.18/kernel/sched/psi.c#L149-L158)).
- **[INFERENCE] Per-run PSI average.** Read `total` at start and end. Then $\text{psi}_{run}=\Delta total_{\mu s}/\Delta t_{\mu s}\times 100$. This is exact and costs two reads per run, and it is the same arithmetic Buck2 uses.

#### 5.2 Load average differs between Linux and macOS

- **Linux:** load is "an exponentially decaying average of nr_running + nr_uninterruptible", sampled every `LOAD_FREQ = 5*HZ+1` with `EXP_1 = 1884`, `EXP_5 = 2014`, `EXP_15 = 2037` ([loadavg.c L18–27](https://github.com/torvalds/linux/blob/v6.18/kernel/sched/loadavg.c#L18-L27); [loadavg.h L18–23](https://github.com/torvalds/linux/blob/v6.18/include/linux/sched/loadavg.h#L18-L23)). **It includes D-state (I/O-blocked) tasks.**
- **macOS (XNU):**
  - `vm.loadavg` returns `averunnable` ([kern_sysctl.c L3818–3835](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_sysctl.c#L3818-L3835)).
  - It is updated every 5 s from `sched_nrun` with `cexp = {exp(-1/12), exp(-1/60), exp(-1/180)}` ([kern_synch.c L455–478](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_synch.c#L455-L478); [sched_average.c L112](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/sched_average.c#L112)).
  - `sched_nrun = sched_run_buckets[TH_BUCKET_RUN] − 1` counts **runnable threads only** ([sched_average.c L288–306](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/kern/sched_average.c#L286-L306)).
- **[INFERENCE]** The same `make -l N` means different things on the two OSes. Load average should not be tgk's cross-platform signal.

#### 5.3 macOS memory pressure

- **Sysctls.**
  - `kern.memorystatus_vm_pressure_level` returns the dispatch level ([kern_memorystatus_notify.c L1884–1910](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_memorystatus_notify.c#L1884-L1910)). Values are `NOTE_MEMORYSTATUS_PRESSURE_NORMAL 0x1`, `WARN 0x2`, `CRITICAL 0x4` ([event_private.h L301–303](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/sys/event_private.h#L301-L303)). On release kernels the OID is `CTLFLAG_MASKED` (hidden from listing); readable by name **[INFERENCE]**.
  - `kern.memorystatus_level = available_pages × 100 / total_pages` ([vm_pageout.c L5283](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/vm/vm_pageout.c#L5283); [kern_memorystatus.c L891](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_memorystatus.c#L891)).
- **Built-in hysteresis.** With the compressor active:
  - warning → critical at `AVAILABLE_NON_COMPRESSED < 12/10 × SWAP_UNTHROTTLE_THRESHOLD`;
  - critical → warning only above `14/10 ×` that threshold;
  - warning → normal above `12/10 × COMPACT_THRESHOLD`
  ([vm_pageout.c L10750–10812](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/vm/vm_pageout.c#L10750-L10812)).
- **Public API.** `DispatchSource.MemoryPressureEvent` with `normal`, `warning` and `critical` ([Apple docs](https://developer.apple.com/documentation/dispatch/dispatchsource/memorypressureevent)).

#### 5.4 Docker attribution

- **Linux.** Each container has its own cgroup ([Docker runtime metrics](https://docs.docker.com/engine/containers/runmetrics/#find-the-cgroup-for-a-given-container)). It is not a descendant of the `tgk` child process tree.
- **macOS.** Docker Desktop runs a "Linux VM". "Memory limit — RAM allocated to the Docker VM — Defaults to 50% of your host's memory", and the CPU limit is configurable ([Docker Desktop settings](https://docs.docker.com/desktop/settings-and-maintenance/settings/)).
- **[INFERENCE]** On macOS, container CPU shows up as the VM process. VM memory is a largely fixed reservation, so it belongs in the *baseline*, not in per-run demand.

---

### 6. Why the current tgk suggestions flap [INFERENCE]

Grounded in `src/server/state.rs:904–1000`:

1. **One noisy statistic drives both directions.**
   - The trigger is the average system CPU over the last ≤ 5 min of 2 s samples: below 60 means increase, above 90 means decrease.
   - A compile-heavy run followed by an I/O or wait phase moves this average by tens of points within minutes, so successive windows land on opposite sides.
2. **No hysteresis or direction lock.**
   - The 10-minute cooldown is symmetric. Buck2 instead uses separate enter and leave thresholds (10 / 5) over different windows (5 s / 30 s), and XNU uses 12/10 vs 14/10 thresholds.
3. **Increase evidence is "waiters existed while the machine looked idle".**
   - Bursty runs look idle in their wait phase.
   - `avg_cpu` excludes Docker container CPU, so the per-run share check under-estimates what +1 run adds.
4. **Decrease targets the group with the highest *instantaneous* CPU.**
   - That penalises whichever group is in its compile phase at that moment, not the group whose extra concurrency hurts.
   - It also cannot see container-heavy groups.
5. **Nothing measures whether a change helped.** There is no record of which runs happened at which concurrency, so the next suggestion has no memory of the last outcome. Dismissals are not remembered either.

---

### 7. Implications for tgk

Recommendations are ranked by impact. Each lists the evidence it rests on.

#### 7.1 (Rank 1) Make suggestions outcome-driven, and stop using the 5-minute window as the trigger

- **What.** Evaluate on run completions. Recompute a group's recommendation only when it has ≥ 5 new finished runs or 1 h has passed. Keep the system window only for the dashboard and for the safety fast path (§7.4 S1–S3).
- **Evidence.**
  - LL holds exactly per sample path ([Little 2011 LL.1/LL.2](https://doi.org/10.1287/opre.1110.0940)).
  - Gunther requires steady-state windows ([§2.5](http://www.perfdynamics.com/Manifesto/USLscalability.html#tth_sEc2.5)).
  - make had to add backlog weights because load signals lag ([job.c L2037–2050](https://git.savannah.gnu.org/cgit/make.git/tree/src/job.c?h=4.4.1#n2037)).

#### 7.2 (Rank 2) New per-run fields

Add to `history`. All are O(1) per run, using a snapshot of a cumulative counter at start and a subtraction at end.

| Column | Definition | Linux | macOS | Backfillable |
|---|---|---|---|---|
| `job_key` TEXT | hash of (grp, normalized command, cwd); index `(grp, job_key, ended_ms)` | ✓ | ✓ | ✓ from `command`, `cwd` |
| `limit_at_start` INT | group `max` when the run started | ✓ | ✓ | ✓ from `audit` (else current) |
| `grp_conc_avg` REAL | $\frac1d\int n_g\,dt$: running runs of the same group, incl. itself | ✓ | ✓ | ✓ sweep over history |
| `all_conc_avg` REAL | same over all tgk runs (all groups) | ✓ | ✓ | ✓ |
| `grp_wait_avg` REAL | $\frac1d\int q_g\,dt$: waiters in the group during the run (queue pressure) | ✓ | ✓ | ✓ from `enqueued_ms`/`started_ms` |
| `sys_busy_cores` REAL | Δ(system busy CPU-seconds)/d, from cumulative CPU tick counters | ✓ | ✓ | ✗ |
| `psi_cpu_some`, `psi_mem_some`, `psi_mem_full`, `psi_io_some`, `psi_io_full` REAL | Δ`total`/Δt × 100 from `/proc/pressure/*` | ✓ | NULL | ✗ |
| `mem_pressure_max` INT | max sampled `kern.memorystatus_vm_pressure_level` (1/2/4) | NULL | ✓ | ✗ |
| `mem_used_max` REAL | max system used-memory % from the 2 s samples during the run | ✓ | ✓ | ✗ |
| `swap_delta` INT | swap used at end − start (already sampled) **[INFERENCE: a better signal is swap-in pages, not verified here]** | ✓ | ✓ | ✗ |
| `oom_or_sigkill` INT | the child was killed by SIGKILL (e.g. the shell's 137 convention) **[INFERENCE]** | ✓ | ✓ | partial (`exit_code`=137) |

Optional, for marginal demand including Docker (Rank 6): a `load_buckets(ts30, busy_cores, mem_used, psi_*, grp, n_running_avg)` table at 30 s resolution, about 86k rows per month per group. Regress system busy cores and used memory on per-group running counts with non-negative least squares. The per-group coefficients are the marginal cost of one more run, including unattributed containers (§7.8).

#### 7.3 (Rank 3) Estimator: local throughput test with confidence

Notation: group *g*, current limit *m*. The run set $R$ contains runs from the last 14 days with outcome ∈ {ok, failed}, plus `*timeout` rows treated as censored at their duration.

1. **Normalize.** For each job key with ≥ 3 runs, $b_j=\operatorname{median}\ln d$. For each run, $y_i=\ln d_i-b_{j(i)}$ and $x_i=\texttt{grp\_conc\_avg}_i$.
2. **Clean set.** Keep runs with other-load at or below its 75th percentile. Other-load is $\texttt{all\_conc\_avg}-x$, plus `psi_cpu_some` on Linux. Also keep only runs with `psi_mem_full < 5` on Linux or `mem_pressure_max = 1` on macOS. The 5 matches Buck2's "settled" threshold.
3. **Slope.** Compute the Theil–Sen slope $s$ of $y$ on $x$, with a 90% Sen CI $[s_{lo},s_{hi}]$ (SciPy algorithm, §2.4). The local model is $d(k)\approx d(1)e^{s(k-1)}$, so group throughput is $X(k)\propto k\,e^{-s(k-1)}$.
4. **Marginal gains.**
   - Up: $G_{up}=\frac{m+1}{m}e^{-s}-1$, with conservative bound $G_{up}^{lo}=\frac{m+1}{m}e^{-s_{hi}}-1$.
   - Down (retrograde test): $X(m-1)\ge X(m)$ iff $s\ge\ln\frac{m}{m-1}$, with conservative test $s_{lo}\ge\ln\frac{m}{m-1}$.
5. **Failure test.** Per band $B_k=\{x\in[k-0.5,k+0.5)\}$, compute the failure share $p_k$, counting failed, timeouts, lost and OOM. Take Wilson 90% intervals (§2.4). There is evidence against level *m* if $\text{lower}(p_m) > \text{upper}(p_{m-1})$.
6. **Machine-wide vs group-specific.** Also fit the Theil–Sen slope of $y$ vs. other-load. If it is significant and larger than $s$, emit no group-level decrease. Instead attach a note naming the busier groups.
7. **USL (only when ≥ 6 distinct integer bands have ≥ 3 runs each).**
   - Fit $r_k-1=\sigma(k-1)+\kappa k(k-1)$ with $r_k=e^{\operatorname{median}(y\mid B_k)}/e^{\operatorname{median}(y\mid B_1)}$, weighted by $n_k$, with σ∈[0,1] and κ≥0, as in R `usl`.
   - Report $N^*=\sqrt{(1-\sigma)/\kappa}$ and the knee $m_{knee}=\min\{m: C(m+1)/C(m)-1<0.10\}$, where $C(k)=k/r_k$.

Worked example **[INFERENCE]**: `e2e-chrome`, m = 2.
- Job-normalized medians: k≈1 → 300 s; k≈2 → 420 s. So $s=\ln 1.4=0.336$.
- From 1 to 2, throughput grew by $2e^{-0.336}-1=+43\%$.
- Predicted 2 → 3: $1.5e^{-0.336}-1=+7\%$. That is below the 10% bar, so **no increase**, even if CPU looks idle.
- If instead k≈2 gave 600 s: $s=\ln 2$ and $X(2)=X(1)$. The second slot adds latency and no throughput. Suggest **decrease to 1** once $s_{lo}\ge\ln 2$.

Caveat: log-linear extrapolation is *pessimistic* for pure contention (κ = 0, where the slowdown ratio between adjacent levels shrinks) and *optimistic* when κ > 0. That is why increases also require the envelope (§7.4) and a trial (§7.6).

#### 7.4 (Rank 4) Safety envelope and fast-path decreases (Bazel / VPA / Buck2-style)

**Memory budget.**
- $M_{budget}=0.67\times M_{total}$ (Bazel default) minus baseline non-tgk memory.
- Baseline = the 50th percentile of used memory in samples with zero tgk runs active. On macOS this also covers the Docker Desktop VM reservation.

**Per-run memory request.**
- $\text{req}_g = 1.15\times P90(\texttt{max\_rss})$ over the last 8 days, following VPA's 0.9 percentile, 0.15 margin and 8 × 24 h window.
- When the Docker regression (Rank 6) exists, use $\max(\text{req}_g,\ \text{marginal\_mem}_g)$.
- With fewer than 5 runs: $\min(1\,\text{GiB}, 0.2 M_{budget})$ (Buck2's unseen-scene headroom).
- After an OOM: ×1.2, at least +100 MiB (VPA).

**Envelopes.**
- Memory: $m_{mem}=\lfloor (M_{budget}-P90(\text{other tgk memory in use}))/\text{req}_g\rfloor$.
- CPU (soft): $m_{cpu}=\lfloor n_{cpu}/(0.6\cdot P75(\texttt{avg\_cpu}/100))\rfloor$, using Bazel's CPU ratio. It only blocks increases.

**Fast-path decreases.** Any of these cuts the limit by one, at most every 24 h per group, and never below 1:
- **S1 (Linux):** ≥ 2 runs in 7 days at $x\ge2$ with `psi_mem_full ≥ 10`. 10 is Buck2's "pressure high" threshold.
- **S2:** ≥ 1 run with `oom_or_sigkill`, or swap grew during ≥ 2 runs at $x\ge2$.
- **S3 (macOS):** ≥ 2 runs at $x\ge2$ with `mem_pressure_max ≥ 2` (warning).

#### 7.5 (Rank 5) Decision table, sample floors and graceful degradation

**Demand gate for any increase.**
- Wait-hours per day $=\lambda_{day}\cdot\overline{W_q}$ from LL must be at least 10 min/day.
- Or ≥ 30% of runs in 7 days waited longer than 10% of the group's median run time.

These thresholds are design choices **[INFERENCE]**.

| Tier | Data available | Increase rule | Decrease rule | Confidence shown |
|---|---|---|---|---|
| 0 | < 5 finished runs, or < 1 day of history | never | S1–S3 only | "insufficient history" |
| 1 | ≥ 10 runs but < 5 runs in two adjacent bands (e.g. always saturated at m, or m = 1) | demand gate ∧ $m+1\le\min(m_{mem},m_{cpu})$ ∧ no S-signal in 7 d → **trial** suggestion (§7.6) | S1–S3 | low |
| 2 | ≥ 5 clean runs in $B_{m-1}$ and in $B_m$ | demand gate ∧ $G_{up}^{lo}\ge 0.10$ ∧ envelope ∧ no failure evidence | S1–S3 ∨ retrograde test ∨ failure test | medium/high (below) |
| 3 | ≥ 6 bands with ≥ 3 runs each | target $=\min(m_{knee},\lfloor N^*\rfloor,m_{mem})$, moving one step per suggestion | same as Tier 2, plus $m>\lfloor N^*\rfloor$ | high |

Confidence label (VPA-like): `conf = min(history_span_days / 7, n_clean_runs / 30)`, clipped to [0,1]. Show "low" below 0.3, "medium" below 0.7, otherwise "high". Report the CI next to the suggestion, for example "+18% throughput (90% CI +6…+29%)".

#### 7.6 (Rank 6) Anti-flap protocol and experiments

1. **Deadband.**
   - Increase only when the lower bound of the gain is ≥ +10%.
   - Throughput-based decrease only when it is confidently retrograde.
   - Between those: hold. This is the analogue of Buck2's 10/5 split thresholds.
2. **Direction lock.** After a suggestion in direction D for group g (accepted or dismissed), suppress the opposite direction until ≥ 10 new runs at the new level, unless an S-signal fires. Safety beats throughput.
3. **Evidence-gated re-suggestion.** Persist dismissals as (group, from, to, n_evidence, ts). Re-suggest the same (from → to) only after evidence has doubled, with exponential backoff of 1 d, 3 d, 7 d. Today a dismissal has no memory.
4. **Trial then verdict.**
   - An accepted Tier-1 or Tier-2 increase starts a trial that records `limit_at_start`.
   - After ≥ 10 runs at the new level, run the §7.3 test on $B_m$ vs $B_{m+1}$ and emit **"keep"** (silent) or **"revert"** with numbers.
   - Only one trial runs machine-wide at a time, so effects are attributable **[INFERENCE]**.
5. **Machine-wide arbitration.** When several groups qualify, rank by wait-hours saved per unit of memory request (`wait_hours_per_day / req_g`) and suggest the top one.

#### 7.7 (Rank 7) Group semantics where the constraint is not CPU or memory

For groups that gate a fixed external pool (browsers, emulators, test databases, ports), throughput-based increases should be off by default or capped by a user-declared pool size. Buck2 models such resources explicitly as pools ([local_resources.md](https://github.com/facebook/buck2/blob/266ec2b395cd7d709538ae7f592d38779a769265/docs/rule_authors/local_resources.md)). For these groups the failure-rate test (§7.3 step 5) is the main signal, for example flaky e2e under contention **[INFERENCE]**.

#### 7.8 (Rank 8) Attribute Docker and other out-of-tree cost

- **Linux:**
  - Option A: map containers created during a run to that run (by start time, label, or `docker events`), then read their cgroup `cpu.stat`, `memory.peak` and `memory.pressure` (§4.4, §5.4).
  - Option B: the system-level NNLS regression from §7.2, which needs no Docker integration.
- **macOS:** only option B is meaningful. Container CPU is inside the VM process, and VM memory is a reservation, defaulting to 50% of host RAM.

#### 7.9 Pitfalls and limits

- **PSI may be absent.** It can be compiled out or disabled by default (`psi=1`) ([Kconfig L709–716](https://github.com/torvalds/linux/blob/v6.18/init/Kconfig#L709-L716)). Treat missing PSI as "unknown", not "no pressure".
- **Linux and macOS CPU signals are not comparable.** Linux load includes I/O-blocked tasks; macOS load counts runnable threads only (§5.2). Use busy-core fraction plus PSI or the pressure level, never load average, for decisions.
- **macOS has no "some/full" stall time.** The pressure level is a three-state signal with its own hysteresis (§5.3). Treat warning-or-worse during a run as the S3 safety signal, and do not try to map it to a percentage.
- **Hybrid CPUs.** On Apple P/E cores and Intel hybrids, `ncpu` overstates usable throughput cores, so the CPU envelope should stay soft **[INFERENCE]**.
- **Wall-clock durations include laptop sleep.** Use a monotonic or "awake" duration if available, or drop runs that span a suspend **[INFERENCE]**.
- **Small `max` limits identifiability.** With m ≤ 2 tgk can at best see bands 1 and 2. Increases rely on the envelope plus trial, never on a USL extrapolation. Gunther himself requires about 6 points.
- **Job-key drift.** Commands with embedded paths or timestamps fragment the job key. Normalize by stripping temp paths and numbers in arguments **[INFERENCE]**.
- **Little's Law is an identity, not a forecast** ("measurement business, not the forecasting business", [Little 2011 p. 538](https://doi.org/10.1287/opre.1110.0940)). Use it for derived measures (concurrency, wait-hours) and consistency checks. Prediction comes from §7.3.

---

## Appendix D: Recommendation UX for tgk concurrency suggestions: lifecycle, anti-flapping, evidence, fatigue

_Section references (§n) in this appendix point to its own sections._

Scope: how first-party rightsizing recommenders decide, present, and manage recommendations; what the alert-fatigue and decision-aid literature says makes people ignore advice; and a proposed lifecycle, message format, and evidence format for tgk's `group.<name>.max` suggestions.

Convention: **FACT** = cited primary source. **[INFERENCE]** = my reasoning about how it applies to tgk. Code is pinned to commits:
- Kubernetes VPA: `kubernetes/autoscaler` tag `vertical-pod-autoscaler-1.8.1`, commit `de59752fd24e25cca63e8e779561b97c9240623a` (abbreviated **VPA@de59752** below).
- tgk: commit `ff329ae`.

---

### 0. What tgk does today and why it flaps

FACT (tgk source, `src/server/state.rs`@ff329ae):
- Window and cooldown: `WINDOW_MS = 5 * 60_000`, `MIN_WINDOW_MS = 60_000`, `SUGGEST_COOLDOWN_MS = 10 * 60_000`, `SWAP_GROWTH_BYTES = 64 << 20` (lines 26–29).
- Cadence: `evaluate_suggestions` runs every 30 s from `housekeeping` (`src/server/mod.rs` lines 160–172).
- Decrease rule: `cpu > 90.0 || mem > 85.0 || swapping` (line 916). The target is the one group with the highest *instantaneous* summed run CPU (`max_by`, line 957).
- Increase rule: `cpu < 60.0 && mem < 70.0` (line 923). Every group that had a waiter in the last 5 min gets +1 as long as its historic per-run average share fits (`propose_increases`, lines 969–987; `machine_share_per_run`, lines 884–895).
- Cooldown: the cooldown is per group and ignores direction. It is stamped when a suggestion is created (line 930) and checked in `suggestion_cooling` (lines 897–902).
- Dismiss: `dismiss_suggestion` only removes the item (lines 768–771). It keeps no record, so the same suggestion can come back once the 10-minute cooldown has passed.

[INFERENCE] These are the mechanisms behind the "all over the place" complaint, compared with the products below:
1. **Window too short for the workload.** The window is 5 minutes, but a test run has a compile phase, then I/O, then Docker phases. A window that lands in an I/O phase says "headroom". The next compile phase then hits >90%. Every product below looks back for days, not minutes (§1).
2. **Means, not percentiles.** Mean CPU hides bursts. Every product below uses percentiles or peak-of-interval aggregation.
3. **No hysteresis tied to the decision.** There is a dead band between 60% and 90%. But "+1 fits under 60%" is a forecast, and "decrease when >90%" is checked against a different statistic: instantaneous load picks the group to cut. Nothing stops a cut of the group that was just raised.
4. **Cooldown ignores direction and outcome.** Ten minutes after a "+1" (accepted or not), a "−1" is allowed. Nothing waits for verification after an accepted change.
5. **Several +1s at once.** Each +1 is checked as if it were the only change, so accepting all of them can overshoot.
6. **Dismiss is forgotten.** The literature shows this is the worst repeat pattern: a repeat after an override is almost always overridden again (§2.1).

---

### 1. First-party rightsizing recommenders

#### 1.1 AWS Compute Optimizer (EC2)

FACTS:
- **Lookback.** "14 days (default), 32 days, or 93 days". The 93-day option needs the paid enhanced infrastructure metrics. ([Rightsizing preferences › Lookback period](https://docs.aws.amazon.com/compute-optimizer/latest/ug/rightsizing-preferences.html#rightsizing-preferences-lookback))
- **Minimum data.** EC2 needs "at least 30 hours of CloudWatch metric data in the past 14 days". Lambda needs 50 invocations in 14 days; otherwise the finding is **Unavailable** with reason **Insufficient data** (or **Inconclusive**). ([Resource requirements](https://docs.aws.amazon.com/compute-optimizer/latest/ug/requirements.html))
- **Refresh.** "The recommendations are refreshed daily." Generation can take up to 24 h. ([Viewing EC2 recommendations](https://docs.aws.amazon.com/compute-optimizer/latest/ug/view-ec2-recommendations.html))
- **Aggregation.** "Compute Optimizer uses the maximum utilization point within each 5 minute time interval to generate EC2 instance recommendations." ([Utilization graphs](https://docs.aws.amazon.com/compute-optimizer/latest/ug/view-ec2-recommendations.html#ec2-utilization-graphs))
- **CPU threshold (percentile).** Options are P90, P95, P99.5; the default is **P99.5**, which "ignores only the top 0.5%" of points. ([CPU utilization threshold](https://docs.aws.amazon.com/compute-optimizer/latest/ug/rightsizing-preferences.html#rightsizing-preferences-metrics-threshold))
- **Headroom.**
  - CPU headroom options: 30%, 20%, 0%; default **20%**.
  - Memory headroom options: 30%, 20%, 10%; default **20%**.
  - Presets:

    | Preset | CPU threshold | CPU headroom | Memory headroom |
    |---|---|---|---|
    | Maximum savings | P90 | 0% | 10% |
    | Balanced | P95 | 30% | 30% |
    | Default | P99.5 | 20% | 20% |
    | Maximum performance | P99.5 | 30% | 30% |

  - Default "targets CPU utilization below 80% for more than 99.5% of the time, and memory utilization below 80%".
  - Balanced "targets CPU utilization below 70% for more than 95% of the time, and memory utilization below 70%".
  - ([Utilization presets](https://docs.aws.amazon.com/compute-optimizer/latest/ug/rightsizing-preferences.html#rightsizing-preferences-metrics-presets))
- **Finding classes.**
  - Under-provisioned: "at least one specification … does not meet the performance requirements".
  - Over-provisioned: can be sized down "and when no specification is under-provisioned".
  - Optimized.
  - Each finding carries **finding reasons** naming the metric, for example "CPU under-provisioned … identified by analyzing the `CPUUtilization` metric … during the look-back period".
  - ([Finding classifications / reasons](https://docs.aws.amazon.com/compute-optimizer/latest/ug/view-ec2-recommendations.html#ec2-recommendations-findings))
  - The API enum is `Underprovisioned | Overprovisioned | Optimized | NotOptimized`. ([InstanceRecommendation](https://docs.aws.amazon.com/compute-optimizer/latest/APIReference/API_InstanceRecommendation.html))
- **Performance risk.**
  - Computed per specification. The instance risk "is calculated as the maximum performance risk score across the analyzed resource specifications".
  - Values run from very low to very high, which is `0`–`4` in the API.
  - A very low risk "means that the instance type is predicted to always provide enough capability".
  - ([Performance risk](https://docs.aws.amazon.com/compute-optimizer/latest/ug/view-ec2-recommendations.html#ec2-performance-risk))
- **Projected utilization (the evidence).**
  - The details page shows "utilization metric graphs for the current instance, overlaid with the projected utilization metrics for the recommendation options". ([Viewing EC2 recommendations](https://docs.aws.amazon.com/compute-optimizer/latest/ug/view-ec2-recommendations.html))
  - A `ProjectedMetric` "represents the projected utilization of a recommendation option had you used that resource during the analyzed period". ([ProjectedMetric](https://docs.aws.amazon.com/compute-optimizer/latest/APIReference/API_ProjectedMetric.html))
  - It is queryable with `stat` = `Maximum | Average` and a `period`. ([GetEC2RecommendationProjectedMetrics](https://docs.aws.amazon.com/compute-optimizer/latest/APIReference/API_GetEC2RecommendationProjectedMetrics.html))
  - Each recommendation also exposes `lookBackPeriodInDays` and `lastRefreshTimestamp`. ([InstanceRecommendation](https://docs.aws.amazon.com/compute-optimizer/latest/APIReference/API_InstanceRecommendation.html))
- **Preview before applying.** The console shows "simulated graphs" of how threshold/headroom settings interact with utilization. ([Utilization presets](https://docs.aws.amazon.com/compute-optimizer/latest/ug/rightsizing-preferences.html#rightsizing-preferences-metrics-presets))
- **Dismiss.** I found no dismiss/snooze state in the Compute Optimizer user-guide pages read here. (Not verified absent product-wide.)

#### 1.2 Google Cloud Recommender: VM machine-type recommendations

FACTS:
- **Observation period.**
  - Recommendations use "system metrics gathered … over the previous 8 days".
  - CPU is "average utilization … over 60-second intervals, so they don't capture short CPU spikes".
  - The algorithm is "less suited" to rare spikes and to "very brief CPU spikes".
  - ([Apply machine type recommendations](https://cloud.google.com/compute/docs/instances/apply-machine-type-recommendations-for-instances))
- **Settle period after a change.**
  - "When you create an instance, recommendations for the instance appear 24 hours after the instance was created. If you change the machine type of an instance, Compute Engine provides any further recommendations within 24 hours after the change."
  - Afterwards they are "refreshed at regular intervals throughout the day".
  - (same page)
- **Materiality floor.** "We also don't show recommendations if the estimated saving is less than $10/month." (same page)
- **Recommendation state machine** ([Key concepts › State](https://cloud.google.com/recommender/docs/key-concepts#state)):
  - `ACTIVE`: no action taken yet. "Active recommendations can be updated when resources change."
  - `CLAIMED`: a response is in progress. "When a recommendation is claimed, Recommender does not update it."
  - `SUCCEEDED` / `FAILED`: an attempt to apply it succeeded or failed.
  - `DISMISSED`: "prevents the recommendation from appearing in the list" and "prevents a recommendation from moving to the `CLAIMED` state".
  - After `CLAIMED`/`SUCCEEDED`/`FAILED` the content is frozen, with "a lifespan of 90 days from the time of the state change".
- **Transitions.** The API offers `markClaimed`, `markDismissed`, `markSucceeded`, `markFailed`, each with optimistic locking via `etag`. `markDismissed` "can be applied to recommendations in ACTIVE state". ([markDismissed](https://cloud.google.com/recommender/docs/reference/rest/v1/projects.locations.recommenders.recommendations/markDismissed); [Use the API](https://cloud.google.com/recommender/docs/using-api))
- **Dismiss keeps updating.** "When a recommendation is dismissed, it will no longer appear as an ACTIVE recommendation. Recommender might continue to update the recommendation with newer content." ([Use the API › Change the state](https://cloud.google.com/recommender/docs/using-api))
- **Restore, not resurface.** Active Assist lists "all applied and dismissed recommendations from the last 90 days" with a **RESTORE** action that "marks the recommendation as active". Dismissed items come back only when restored by hand. ([Apply, dismiss, or restore](https://cloud.google.com/recommender/docs/active-assist/apply-dismiss-restore-recommendations))
  - In the Compute Engine VM list, dismissing "de-emphasizes it in the table but does not hide it" (dimmed). ([Apply machine type recommendations › Dismiss and restoring](https://cloud.google.com/compute/docs/instances/apply-machine-type-recommendations-for-instances))
- **Validity check at apply time.** Operation groups include a `test` operation that "checks whether the current machine type is the same as when the recommendation was made". ([Key concepts › Operation groups](https://cloud.google.com/recommender/docs/key-concepts#operation_groups))
- **Evidence object ("insight").**
  - Recommendations reference insights that carry `observationPeriod`: "The source data used to generate the insight ends at lastRefreshTime and begins at (lastRefreshTime - observationPeriod)". ([Insight REST](https://cloud.google.com/recommender/docs/reference/rest/v1/projects.locations.insightTypes.insights))
  - Example insight: `"description": "Predicted CPU usage is 0.1 vCPUs."`, `"observationPeriod": "604800s"`, `"severity": "LOW"`. ([VM insights](https://cloud.google.com/compute/docs/instances/view-and-understand-vm-insights))
- **Impact and priority.** Each recommendation has a mandatory `primaryImpact` (COST/PERFORMANCE/…), optional additional impacts, and priority `P1`–`P4` (default `P4`). ([Key concepts](https://cloud.google.com/recommender/docs/key-concepts))

#### 1.3 Azure Advisor (VM / VMSS rightsizing)

FACTS ([Advisor cost recommendations](https://learn.microsoft.com/en-us/azure/advisor/advisor-cost-recommendations)):
- **Lookback.** Default 7 days. "The available lookback periods are 7, 14, 21, 30, 60, and 90 days." After a change "it might take up to 48 hours for the recommendations to be updated."
- **Aggregation.** "Metrics are sampled every 30 seconds, aggregated to 1 minute, and then further aggregated to 30 minutes (taking the max of average values while aggregating to 30 minutes)."
- **Targets on the recommended size.** Azure decides "user-facing" from the CPU utilization pattern:
  - User-facing: "P95 of CPU and Outbound Network utilization at 40% or lower …; P99 of Memory utilization at 60% or lower".
  - Non-user-facing: "P95 … at 80% or lower …; P99 of Memory utilization at 80% or lower".
- **Shutdown rule.** "P95 of the maximum value of CPU utilization summed across all cores is less than 3%" and "P100 of average CPU in last 3 days … <= 2%".

FACTS on states ([Dismiss and postpone](https://learn.microsoft.com/en-us/azure/advisor/advisor-dismiss-postpone); [Manage recommendation state](https://learn.microsoft.com/en-us/azure/advisor/advisor-azure-state-management)):
- **Postpone** = "Temporarily hide an item for a set period—1, 7, 30, or 90 days. After that, it automatically reappears."
- **Dismiss** = "Permanently remove an item from view until you choose to reactivate it." Dismissing asks for "a Reason for Dismissal".
- **Completed + system verification.**
  - "Azure Advisor automatically checks every 24 hours whether a recommendation has been addressed". Verified items become "Completed … System-verified", and "Once a recommendation is System verified, the state becomes final". User-marked completion shows as "Marked completed".
- **Suppression API.** Snooze/dismiss is a "suppression" with a `ttl` ("The duration for which the suppression is valid", e.g. `"07:00:00:00"`) and an `expirationTimeStamp`. ([Suppressions – Create](https://learn.microsoft.com/en-us/rest/api/advisor/suppressions/create?view=rest-advisor-2025-01-01))

#### 1.4 Kubernetes Vertical Pod Autoscaler (VPA@de59752)

FACTS (all links are to `https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/…`):
- **Update modes** ([`pkg/apis/autoscaling.k8s.io/v1/types.go` L216–248](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/apis/autoscaling.k8s.io/v1/types.go#L216-L248)):
  - `Off`: "autoscaler never changes Pod resources. The recommender still sets the recommended resources … This can be used for a 'dry run'."
  - `Initial`: only at pod creation.
  - `Recreate`: evict and recreate.
  - `Auto`: "Currently this is equivalent to Recreate", now **Deprecated**.
  - Plus `InPlaceOrRecreate` and `InPlace`.
- **Recommendation fields** ([types.go L394–415](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/apis/autoscaling.k8s.io/v1/types.go#L394-L415)):
  - `Target`: recommended.
  - `LowerBound`: "not guaranteed to be sufficient … however running with less resources is likely to have significant impact".
  - `UpperBound`: "Any resources allocated beyond this value are likely wasted".
  - `UncappedTarget`: target "based only on actual resource usage, not taking into account the ContainerResourcePolicy … Used only as status indication".
- **Defaults** ([`pkg/recommender/config/config.go` L115–135](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/recommender/config/config.go#L115-L135)):
  - `MetricsFetcherInterval: 1 * time.Minute`
  - `SafetyMarginFraction: 0.15`
  - Target/Lower/Upper percentiles `0.9 / 0.5 / 0.95` for both CPU and memory
  - `ConfidenceIntervalCPU/Memory: 24 * time.Hour`
  - `PodMinCPUMillicores: 25`, `PodMinMemoryMb: 250`
- **History decay** ([`pkg/recommender/model/aggregations_config.go` L67–77](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/recommender/model/aggregations_config.go#L67-L77)):
  - `DefaultCPUHistogramDecayHalfLife = time.Hour * 24`
  - `DefaultMemoryHistogramDecayHalfLife = time.Hour * 24`
  - Memory peaks are taken per `DefaultMemoryAggregationInterval = 24h` over `DefaultMemoryAggregationIntervalCount = 8` intervals.
  - Histogram buckets grow by 5% (`DefaultHistogramBucketSizeGrowth = 0.05`).
- **Estimator.** Each bound is `percentile(decaying histogram) × (1 + 0.15)`. See `WithCPUMargin` ([`pkg/recommender/logic/estimator.go` L114–135](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/recommender/logic/estimator.go#L114-L135)) and `CreatePodResourceRecommender` ([`recommender.go` L130–148](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/recommender/logic/recommender.go#L130-L148)).
- **Confidence from data sufficiency** ([estimator.go L186–198](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/recommender/logic/estimator.go#L186-L198)):
  ```go
  lifespanInDays := float64(s.LastSampleStart.Sub(s.FirstSampleStart)) / float64(confidenceInterval)
  samplesAmount := float64(s.TotalSamplesCount) / confidenceInterval.Minutes()
  return math.Min(lifespanInDays, samplesAmount)
  // estimate × (1 + multiplier/confidence)^exponent
  ```
  - Upper bound: multiplier 1, exponent +1. Comment: "No history: *INF … 12h history: *3 … 24h history: *2 … 1 week history: *1.14".
  - Lower bound: multiplier 0.001, exponent −2. Comment: "5m history: *0.6 … 30m: *0.9 … 60m: *0.95".
  - Source: [recommender.go L150–178](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/recommender/logic/recommender.go#L150-L178). Thin history widens the band, so the system is "less eager" to act.
- **Act only outside the band, or when the change is material and things have settled** ([`pkg/updater/priority/update_priority_calculator.go` L129–147](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/updater/priority/update_priority_calculator.go#L129-L147)): "The update is allowed in following cases:
  - the request is outside the recommended range …
  - the pod lives for at least the duration of PodLifetimeUpdateThreshold and the resource diff is >= MinChangePriority.
  - a vpa scaled container OOMed in less than evictAfterOOMThreshold of startup…"
  - Defaults: `DefaultUpdateThreshold: 0.1`, `PodLifetimeUpdateThreshold: time.Hour * 12`, `EvictAfterOOMThreshold: 10 * time.Minute` ([`pkg/updater/config/config.go` L77–79](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/updater/config/config.go#L77-L79)).
  - `ResourceDiff = Σ |request − recommended| / request` ([`priority_processor.go` L89–93](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/updater/priority/priority_processor.go#L89-L93)).
  - In short: a safety signal (quick OOM) bypasses the 12-hour settle gate, but ordinary drift does not.
- **Conditions.** A `LowConfidence` condition type is defined ([types.go L421–437](https://github.com/kubernetes/autoscaler/blob/de59752fd24e25cca63e8e779561b97c9240623a/vertical-pod-autoscaler/pkg/apis/autoscaling.k8s.io/v1/types.go#L421-L437)). A grep of `pkg/` at this commit found no non-test code that sets it, so in practice confidence shows only through the bounds.

#### 1.5 Anti-flapping primitives (control-loop products)

FACTS:
- **Kubernetes HPA** ([HPA docs](https://kubernetes.io/docs/concepts/workloads/autoscaling/horizontal-pod-autoscale/); source `kubernetes/website`@`d10165c` [`horizontal-pod-autoscale.md` L145–150, L219–224, L480–499, L553–559](https://github.com/kubernetes/website/blob/d10165c25f39a0f549dd7a7ec09b84fd7c6dab0d/content/en/docs/concepts/workloads/autoscaling/horizontal-pod-autoscale.md)):
  - Tolerance: it skips scaling "if the ratio is sufficiently close to 1.0 (within a configurable tolerance, 0.1 by default)".
  - Scale-down stabilization: the controller "considers all recommendations within a configurable window choosing the highest", default 5 min (`stabilizationWindowSeconds: 300`). This "approximates a rolling maximum".
  - "For scaling up there is no stabilization window."
  - The docs call oscillation "_thrashing_, or _flapping_ … similar to the concept of _hysteresis_".
- **Prometheus alerting rules** ([`alerting_rules.md`@v3.5.0 L38–47](https://github.com/prometheus/prometheus/blob/v3.5.0/docs/configuration/alerting_rules.md)):
  - `for:` keeps an alert *pending* until the condition holds across evaluations for the duration.
  - `keep_firing_for` "tells Prometheus to keep this alert firing for the specified duration after the firing condition was last met … to prevent situations such as flapping alerts".
- **Alertmanager defaults** ([`configuration.md`@v0.28.1 L212–227](https://github.com/prometheus/alertmanager/blob/v0.28.1/docs/configuration.md)): `group_wait` 30s, `group_interval` 5m, `repeat_interval` 4h ("Usually ~3h or more").

#### 1.6 Cross-product summary

| | AWS CO | GCP | Azure | VPA |
|---|---|---|---|---|
| Lookback | 14 d (32/93) | 8 d | 7 d (to 90) | decaying, half-life 24 h |
| Min data | 30 h in 14 d | 24 h after create/change | — | confidence = min(days span, samples/1440) |
| Statistic | max per 5 min → P99.5 (P90/P95) | 60 s average | max of averages per 30 min → P95 CPU / P99 memory | P50/P90/P95 of histogram |
| Headroom | 20% default | — | target ≤40%/80% CPU | +15% margin |
| Refresh | daily | several times/day | 24 h verification | 1 min fetch; update gated 12 h / 10% |
| Dismiss | (not found) | manual restore only | permanent until reactivated; postpone 1/7/30/90 d | n/a (mode `Off` = advice only) |
| Post-apply | — | SUCCEEDED/FAILED (user-marked) | system-verified Completed | — |

[INFERENCE] The key ratio is **decision cadence ≪ lookback**. Those products refresh daily or several times a day against days of history and act only on material changes. tgk refreshes every 30 s against 5 minutes. That gives it about 2,000× less evidence per decision than GCP's 8 days.

---

### 2. Alert and recommendation fatigue: what makes users ignore advice

#### 2.1 Ancker et al. 2017 (BMC Med Inform Decis Mak 17:36)

FACTS ([Ancker et al. 2017](https://bmcmedinformdecismak.biomedcentral.com/articles/10.1186/s12911-017-0430-8)): retrospective cohort of 112 primary-care clinicians, 1,266,325 reminders and 326,203 drug alerts.
- "Likelihood of reminder acceptance dropped by **30% for each additional reminder** received per encounter (IRR = 0.70), and by **10% for each five percentage point increase in proportion of repeated reminders** (IRR = 0.90)."
- About a quarter of reminders (median 26.2%) and a third of drug alerts (31.8%) were repeats for the same patient within the year.
- **Repeat after an override:**
  - Reminders: "if the first instance was overridden, the chance of subsequent instances being overridden was 87.9%", versus 51.9% if the first was accepted.
  - Drug alerts: 99.9% versus 58.4%.
- No evidence of time-based desensitization for new alerts. No effect of workload per se.
- Conclusion: "Reducing within-patient repeats may be a promising target."

[INFERENCE] The tgk analogue of "same patient" is the same group and the same direction. Re-showing a suggestion the user dismissed is the strongest predictor of being ignored, and it trains the user to ignore *other* suggestions too, through the per-encounter volume effect.

#### 2.2 van der Sijs et al. 2006 (JAMIA 13:138–147)

FACTS ([van der Sijs et al. 2006, PMC1447540](https://pmc.ncbi.nlm.nih.gov/articles/PMC1447540/)):
- "Drug safety alerts are overridden by clinicians in **49% to 96%** of cases."
- "The most important reason for overriding was alert fatigue caused by poor signal-to-noise ratio because the alert was not serious, was irrelevant, or was shown repeatedly."
- Table 3, "Factors for Appropriate and Useful Alerts", includes:
  - "Action should follow the alert (is required and is possible)"
  - "Justification of the recommendation should be shown, no black-box warnings"
  - "initial triage should be possible at a glance"
  - "More information should be easily accessible"
  - "Seriousness of the alerts should be clear"
  - "Alternative action should be presented"
  - "Annoying repetition should be prevented, turning off the alert (for a certain period) should be possible"
  - "Reasons for any noncompliance should be requested"
- The first step is "reducing the number of inappropriate (false positive) alerts".

#### 2.3 Bates et al. 2003, "Ten Commandments for Effective Clinical Decision Support" (JAMIA 10:523–530)

FACTS ([Bates et al. 2003, PMC264429](https://pmc.ncbi.nlm.nih.gov/articles/PMC264429/)):
- #5 "Recognize that Physicians Will Strongly Resist Stopping": suggestions not to order were "accepted only 5% of the time".
- #6 "Changing Direction Is Easier than Stopping": suggesting the appropriate alternative was accepted "almost half the time".
- #7 "Simple Interventions Work Best": "if you cannot fit a guideline on a single screen, clinicians will not be happy".
- #9 "Monitor Impact, Get Feedback, and Respond":
  - "For strongly 'action-oriented' suggestions, we try to have clinicians respond positively more than **approximately 60%** of the time" (a threshold "reached empirically and somewhat arbitrarily").
  - "if numerous suggestions are delivered that rarely are useful, clinicians will simply extinguish and miss even very important suggestions."

#### 2.4 Google SRE book, ch. 6 "Monitoring Distributed Systems"

FACTS ([SRE book ch. 6](https://sre.google/sre-book/monitoring-distributed-systems/)):
- "When pages occur too frequently, employees second-guess, skim, or even ignore incoming alerts, sometimes even ignoring a 'real' page that's masked by the noise."
- "Every page should be actionable." "Every page response should require intelligence. If a page merely merits a robotic response, it shouldn't be a page." "Pages should be about a novel problem or an event that hasn't been seen before." "I can only react with a sense of urgency a few times a day before I become fatigued."
- Questions to ask: "Will I ever be able to ignore this alert, knowing it's benign? When and why will I be able to ignore this alert, and how can I avoid this scenario?"
- "We avoid 'magic' systems that try to learn thresholds or automatically detect causality." "Rules that generate alerts for humans should be simple to understand and represent a clear failure."
- Resolution: "Observing CPU load over the time span of a minute won't reveal even quite long-lived spikes". Their fix is per-second sampling into "buckets of 5% granularity", aggregated every minute.
- Sub-critical issues belong on "a dashboard that monitors all ongoing subcritical problems" rather than email or interrupts.

#### 2.5 Control and trust in algorithmic advice

FACTS:
- **Algorithm aversion** ([Dietvorst, Simmons & Massey 2018, Management Science 64(3)](https://faculty.wharton.upenn.edu/wp-content/uploads/2016/08/Dietvorst-Simmons-Massey-2018.pdf), doi:10.1287/mnsc.2016.2643): people avoid algorithms once they have seen them err (citing Dietvorst et al. 2015).
- **Small control helps a lot.**
  - Study 1: "only 32% of participants in the can't-change condition chose to use the model's forecasts, 73% … change-10 … and 76% … adjust-by-10".
  - Study 2: use was 71%, 71%, 68% for adjust-by-10/5/2. Users want "*some* control … not … *greater* control".
  - Study 3: modifiability raised satisfaction and later reliance on the model.
- **Explanation aims** ([Tintarev, RecSys'07](https://www.macs.hw.ac.uk/~dwcorne/ACMRecSys07/p203-tintarev.pdf), Table 1, from Tintarev & Masthoff): Transparency, **Scrutability ("Allow users to tell the system it is wrong")**, Trust, **Effectiveness ("Help users make good decisions")**, Persuasiveness, Efficiency, Satisfaction.
- **Confidence display.** In focus groups (n=67), "most of the participants felt that information about recommendation confidence should be omitted altogether … Rather, the participants felt that uncertain recommendations should simply be omitted."

[INFERENCE] For tgk:
1. Gate on confidence instead of showing low-confidence suggestions with a badge. Show sufficiency ("based on 34 runs over 5 days") as evidence, not as a probability.
2. Let accept take an edited value within ±1 (bounded adjustment).
3. Ask for a one-key dismiss reason. This is van der Sijs's "reasons for noncompliance" and Azure's "Reason for Dismissal", and it is also scrutability.

---

### 3. Explainability: what evidence to show

FACTS (from §1):
- **AWS.** Shows the finding class, the finding reason naming the metric and the lookback, performance risk for current *and* recommended options, and utilization graphs with projected overlays "had you used that resource during the analyzed period". It also exposes `lookBackPeriodInDays` and `lastRefreshTimestamp`.
- **GCP.** Shows a human-readable description, a typed impact (`primaryImpact`), priority, and `lastRefreshTime`. Linked insights carry `observationPeriod` and a quantitative description ("Predicted CPU usage is 0.1 vCPUs").
- **Azure.** Documents the exact percentile targets the recommended size must meet (P95 CPU ≤ 40/80%, P99 memory ≤ 60/80%).
- **VPA.** Exposes target plus lower/upper bounds, so a consumer can see the range as well as the point estimate.

[INFERENCE] Minimum evidence set for a tgk suggestion, each item mapped to a precedent:
1. **What was observed, with window and sample size.** Example: "p50 wait 4m10s (p95 11m) across 34 runs, 5 days" (AWS finding reason + lookback; GCP observationPeriod).
2. **Why it is safe or necessary.** Resource percentiles against explicit targets. Example: "system CPU p95 48% (target ≤ 80%), memory p99 55% (≤ 80%)" (Azure targets; AWS presets).
3. **Expected effect, current → projected, for the benefit and the cost.** Example: "wait p50 4m → ~1m; memory p99 55% → ~68%" (AWS projected utilization overlay; GCP impact). The projection should be a replay of the observed window, not a model claim (AWS "had you used that resource during the analyzed period").
4. **Risk class.** Low/Medium/High, defined as the max over resources (AWS performance risk = max across specifications).
5. **Freshness.** "updated 12 min ago" (`lastRefreshTime`).
6. **What happens on dismiss.** The re-show condition, stated up front, so dismissing is not a gamble.
7. **Details on demand.** Window graph and per-run table behind a `?` key (van der Sijs: concise at a glance, more information easily accessible).

---

### 4. Platform limits that affect evidence (Linux vs macOS)

FACTS:
- **Linux PSI** ([kernel docs: PSI](https://docs.kernel.org/accounting/psi.html)):
  - "The 'some' line indicates the share of time in which at least some tasks are stalled on a given resource."
  - "The 'full' line indicates the share of time in which all non-idle tasks are stalled".
  - Exposed as `avg10/avg60/avg300` and `total`.
  - "CPU full is undefined at the system level".
- **Linux `MemAvailable`** ([kernel docs: proc](https://docs.kernel.org/filesystems/proc.html)): "An estimate of how much memory is available for starting new applications, without swapping."
- **macOS memory pressure.** The public API exposes discrete memory-pressure events: `normal`, `warning`, `critical`. ([Apple: DispatchSource.MemoryPressureEvent](https://developer.apple.com/documentation/dispatch/dispatchsource/memorypressureevent))
- **Docker Desktop (Mac, and Linux with Desktop)** runs containers in a Linux VM with "Memory limit: RAM allocated to the Docker VM … Defaults to 50% of your host's memory", "Swap … 1 GB default", and a "CPU limit". ([Docker Desktop settings › VM resources](https://docs.docker.com/desktop/settings-and-maintenance/settings/))

[INFERENCE]
- **Stall evidence by platform.** On Linux, evidence can say "tasks stalled on memory 12% of the time (PSI full avg60)". That is a direct harm signal and fits SRE's "symptoms over causes". macOS has no PSI equivalent in this data, only a three-level pressure state. So macOS decrease suggestions need coarser evidence ("memory pressure was *warning* for 9 of the last 30 min") and should usually carry lower confidence.
- **Docker CPU.** Docker containers are not children of the wrapped process tree, so per-run CPU/RSS under-counts Docker-heavy groups on both OSes.
  - On macOS the cost lands in the VM process and is capped by the VM's own limits. Host memory % can therefore look fine while the VM is starved.
  - "Expected effect" for Docker-heavy groups should come from *system-level deltas correlated with that group's concurrency*, not per-run attribution. The message should say so ("includes Docker VM").
- **Swap.** On macOS, swap growth alone (the current `SWAP_GROWTH_BYTES`) is a weak harm signal. The OS pages compressed memory out readily, and Docker's VM swap is separate. Prefer pressure state.

---

### 5. Implications for tgk (ranked)

#### R1. Replace minute-scale decisions with run-scale evidence over days (highest impact on flapping)
- **Evidence:** AWS 14 d / 30 h minimum; GCP 8 d; Azure 7 d; VPA 24 h half-life with confidence = min(span-days, samples/1440); Ancker/van der Sijs (false positives drive fatigue).
- **Proposal [INFERENCE]:**
  - Keep 2 s sampling. Bucket CPU% and mem% per second into 5%-wide buckets (SRE) and **retain per-group busy-period histograms for 7 days with a 24 h decay half-life** (VPA).
  - Generate suggestions **at most every 15 min**. Show a new one only after its rule has held across **≥3 distinct busy periods spanning ≥2 h** (Prometheus `for`).
  - **Minimum data per group:** ≥20 completed runs in the lookback, including ≥10 at the current `max` (AWS's 30 h / Lambda's 50 invocations analogue). Otherwise state `insufficient data`, shown only in the details pane, never as a suggestion (Tintarev: omit uncertain recommendations).

#### R2. Use percentiles with explicit headroom targets, as one profile the user picks
- **Evidence:** AWS presets (Default: CPU < 80% for 99.5% of time, memory < 80%; Balanced: 70%/P95); Azure user-facing (P95 CPU ≤ 40%, P99 memory ≤ 60%) versus non-user-facing (80/80).
- **Proposal [INFERENCE]:** profiles `responsive` (P95 CPU ≤ 60%, P99 mem ≤ 70%), `balanced` (P95 CPU ≤ 80%, P99 mem ≤ 80%, default), `throughput` (P95 CPU ≤ 90%, P99 mem ≤ 85%). The machine is shared with the user's IDE, which is the "user-facing" component.
  - **Increase rule:** waiting is material (p50 wait ≥ 1 min *and* queue non-empty in ≥25% of busy time), *and* the projected P95/P99 at `max+1` stays under target.
  - **Decrease rule:** a harm signal is present. On Linux: PSI memory `full` avg60 > 5% in ≥2 periods, OOM kills, or a rising timeout rate. On macOS: pressure ≥ `warning` for ≥10 of 30 min. Mere high CPU% is not harm: a CPU-saturated build is doing work.
  - **Hysteresis band:** the decrease rule uses different, harm-based signals from the increase rule's headroom forecast. With a VPA-style band, the "do nothing" zone becomes wide.

#### R3. Hard anti-reversal and settle rules
- **Evidence:** GCP "further recommendations within 24 hours after the change"; VPA `PodLifetimeUpdateThreshold` 12 h with a quick-OOM bypass; HPA downscale stabilization = rolling max over the window; Bates #9 (monitor impact).
- **Proposal [INFERENCE]:**
  - After any change to `group.X.max` (accepted or manual), group X enters **SETTLING** for `max(24 h, 10 runs at new value)`. No ordinary suggestions are made for X during SETTLING.
  - **Opposite-direction lockout of 72 h** after an accepted change. Only two paths override it: the **safety path** (OOM kill or PSI-full/critical pressure attributable to X; VPA quick-OOM analogue) or the **verification path** (R5).
  - At most **one non-safety increase in flight machine-wide**: until the previous increase is VERIFIED, other groups' increases wait. Their projections assumed the old load.

#### R4. Dismiss with memory, snooze with timers, auto-expiry
- **Evidence:** Ancker (87.9–99.9% re-override after an override; −10% acceptance per +5 pp repeats); Azure postpone 1/7/30/90 d versus dismiss-until-reactivated with a reason; GCP dismissed items stay dismissed (restore manually) and the API rejects claim-after-dismiss; Alertmanager `repeat_interval` 4 h; van der Sijs ("turning off the alert (for a certain period)").
- **Proposal [INFERENCE]:** suppression record `{group, direction, to_value, evidence_snapshot, reason, until}`.
  - **Dismiss** (`d`): one-key reason, `[n]ot now / [w]rong / [i] prefer current`. Suppress that (group, direction) until **any** of:
    - (a) `max` changes;
    - (b) a *material* evidence change versus the snapshot. For increases: p50 wait ≥ 2× the snapshot **and** ≥ +2 min. For decreases: harm-incident count doubles.
    - (c) 30 days pass.

    A `wrong` reason also raises that rule's evidence bar for the group by one step (for example ≥4 busy periods), which is scrutability.
  - **Never** (`D`): per-group, per-direction, until manually restored from a "Dismissed" list (Azure dismiss / GCP restore).
  - **Snooze** (`s`): 1 d / 7 d. When it expires, re-evaluate and re-show only if the rule still holds (Azure postpone).
  - **Auto-expiry:** an ACTIVE suggestion not re-confirmed for 24 h, or whose rule has been false for 2 h (`keep_firing_for`-style), becomes EXPIRED and disappears silently. If its evidence later returns, it is a new suggestion.
  - **Rate limits:** ≤1 visible suggestion per group; ≤3 new non-safety suggestions per day machine-wide (SRE "a few times a day"; Ancker −30% per additional alert).

#### R5. Post-acceptance verification and data-backed revert
- **Evidence:** Azure 24 h system verification, "System-verified" Completed; GCP `SUCCEEDED`/`FAILED`; Bates #9; tgk already stores per-run `enqueued_ms/started_ms/ended_ms/outcome/avg_cpu/max_rss` (`src/server/db.rs` `HistoryRow`, L77–90) and config-change audit rows.
- **Proposal [INFERENCE]:** on accept, snapshot a **baseline**: per-group p50/p95 of wait, run time, and turnaround (wait + run), timeout/failure rate, and system P95 CPU / P99 mem / PSI at the old max, over the lookback. VERIFYING lasts until ≥10 runs at the new value (cap 7 d; below that, `inconclusive`).
  - Compare **turnaround**, not run time alone. +1 concurrency legitimately makes each run slower; what matters is whether the user's command finishes sooner. Normalize run time per command (`command`+`cwd`) to avoid mix shift.
  - **Revert criteria:** turnaround p50 worse by ≥15%; or failure/timeout rate up ≥2× with ≥3 extra failures; or new harm incidents attributable to the group. Then emit a REVERT suggestion with the before/after evidence. This is the only non-safety path around the 72 h lockout.
  - Otherwise mark VERIFIED and show a single passive line in the audit/dashboard (not an interrupt; SRE: dashboards for sub-critical items).
- **Track acceptance rate per rule** (accepted / (accepted + dismissed `wrong`)). If it falls below ~60% over the last 10 (Bates), tighten that rule's thresholds automatically and log the change.

#### R6. Message and evidence format (one screen, triage at a glance, details on `?`)
- **Evidence:** van der Sijs Table 3; Bates #7 (single screen); AWS current-versus-projected; GCP impact + observationPeriod; Dietvorst (modifiable acceptance); Bates #6 (offer the alternative).

Increase:
```
↑ e2e-chrome  max 2 → 3                     risk: low · 34 runs / 5 days · updated 6m ago
  Why     runs queued in 41% of busy time; wait p50 4m10s (p95 11m)
          while system CPU p95 48%, memory p99 55% (profile: balanced ≤80/80)
  Expect  wait p50 4m → ~1m · turnaround p50 9m → ~6m
          CPU p95 48% → ~63% · memory p99 55% → ~68% (+1 run ≈ 6.5% RAM, measured; incl. Docker)
  [a]ccept  [e]dit (2–4)  [s]nooze 1d/7d  [d]ismiss — won't return unless wait doubles (≥8m) or max changes  [?]why
```
Decrease (safety path):
```
↓ docker-it  max 3 → 2                      URGENT: memory stalls · Linux PSI
  Why     memory full-stall 12% (avg60) in 3 of the last 4 periods with 3 docker-it runs;
          1 OOM kill (containerd-shim) 14:02; none at ≤2 runs in 5 days
  Expect  memory p99 93% → ~74%; wait p50 0s → ~2m
  [a]ccept  [s]nooze 1h  [d]ismiss  [?]why
```
Verification and revert:
```
✓ e2e-chrome  max 3 verified (accepted 2d ago, 18 runs): turnaround p50 9m → 6m10s (−31%); run time +38% (expected)
↺ unit-rs     max 4 → 3 (revert)            accepted 3d ago, 22 runs since
  Why     turnaround p50 2m10s → 2m50s (+31%); run time p50 +62% (same commands); wait unchanged (≈0)
  [a]ccept  [k]eep 4  [?]why
```
- **`?` details pane:** sparkline of the window; table of the busy periods used; the exact rule with thresholds; the dismissal rule; the platform note ("macOS: pressure level only, no PSI").
- **Protocol change [INFERENCE]:** `proto::Suggestion` (`id, group, from, to, reason, created_ms`; `src/proto.rs` L188–195) needs `kind (increase|decrease|revert)`, `state`, `risk`, `evidence {window_ms, runs, observed[], projected[]}`, `refreshed_ms`, `expires_ms`, `dismiss_rule`. Accept also needs an optional edited value.

#### R7. Projected effect: replay, don't extrapolate means
- **Evidence:** AWS ProjectedMetric = "had you used that resource during the analyzed period"; VPA bounds; SRE "avoid magic".
- **Proposal [INFERENCE]:**
  - **Queue benefit:** replay the recorded arrivals (`enqueued_ms`) and service times (run durations at the current concurrency) for the lookback through a c-server FIFO with `c = max+1` to get projected wait percentiles. Inflate service time by the slowdown measured between concurrency levels already observed, if any. Otherwise show a range, which is VPA's lower/upper idea.
  - **Resource cost:** measured system-level P95/P99 at concurrency k versus k−1 for this group, which captures unattributed Docker load. Fall back to per-run share only when no such pairs exist, and say so.
  - Never claim precision. Use "~" and ranges.

#### Recommendation lifecycle (states, transitions, timers)

```
              rule holds ≥3 busy periods/≥2h, data sufficient, not suppressed/settling
  (none) ─────────────────────────────────────────────────────────────▶ ACTIVE
  (none) ── safety trigger ×2 consecutive evals (bypasses settle/lockout) ─▶ ACTIVE(urgent)

  ACTIVE ── evidence refresh (≤15 min) ──▶ ACTIVE (updated in place; etag-like rev++)
  ACTIVE ── rule false ≥2h, or not re-confirmed 24h ──▶ EXPIRED (silent)
  ACTIVE ── max changed by anyone ──▶ OBSOLETE (silent; GCP 'test' op analogue)
  ACTIVE ── s ──▶ SNOOZED(until=+1d|+7d) ── timer ──▶ re-evaluate ──▶ ACTIVE | (none)
  ACTIVE ── d(reason) ──▶ DISMISSED{snapshot} ── material change | 30d | max changed ──▶ (eligible again)
  ACTIVE ── D ──▶ SUPPRESSED(group,direction) ── manual restore ──▶ (eligible)
  ACTIVE ── a[/e value] ──▶ APPLIED (config_set; on error → FAILED, shown once)
  APPLIED ──▶ VERIFYING{baseline} [SETTLING ≥24h & ≥10 runs; opposite-direction lockout 72h]
  VERIFYING ── ≥10 runs, criteria OK ──▶ VERIFIED (passive line)
  VERIFYING ── regression criteria ──▶ VERIFIED✗ + new ACTIVE(kind=revert)
  VERIFYING ── 7d without ≥10 runs ──▶ INCONCLUSIVE (passive line)
```

Timers summary [INFERENCE; each anchored to a cited precedent]:

| Timer | Value | Precedent |
|---|---|---|
| sample | 2 s (keep) | — |
| suggestion refresh | 15 min | GCP "regular intervals throughout the day"; AWS daily |
| persistence | ≥3 busy periods over ≥2 h | Prometheus `for` |
| lookback | 7 d, 24 h half-life | Azure 7 d; VPA 24 h |
| minimum data | ≥20 runs, ≥10 at current max | AWS 30 h; Lambda 50 invocations |
| settle | max(24 h, 10 runs) | GCP 24 h; VPA 12 h |
| opposite-direction lockout | 72 h | — |
| stale expiry | 24 h unconfirmed, or rule false 2 h | `keep_firing_for` |
| snooze | 1 d / 7 d | Azure 1/7/30/90 |
| dismiss memory | until material change or 30 d | GCP/Azure: until restored |
| verification | ≥10 runs, cap 7 d | Azure 24 h checks |
| caps | 1 visible per group, ≤3 new per day | SRE; Ancker |

#### Pitfalls and limits
- **Low run volume.** Laptops and idle groups may never reach 20 runs per week, so suggestions will be rare. That is the intended trade-off: no suggestion is better than a noisy one (Tintarev; SRE). Show "collecting data" only in details.
- **Workload drift.** A branch switch or new test suite changes run cost. Per-command normalization and the 24 h decay mitigate this, but verification can still be confounded. Report `inconclusive` rather than guessing.
- **Docker attribution** is system-level correlation, which is noisy when several groups overlap in time. Require the group's concurrency to be the varying factor across the compared periods.
- **macOS** has no PSI-equivalent stall percentages in this data, Docker runs in a VM with its own limits, and swap is a poor signal there. Expect lower confidence and fewer decrease suggestions on macOS.
- **User override of verification.** If the user re-raises after a revert, treat it as a manual change: settle again, and record "user prefers" so the system does not ping-pong. This is Dietvorst's control effect.
- **Numbers above are [INFERENCE] defaults.** Calibrate them by logging acceptance per rule (Bates's ~60% target) before tightening or loosening.

---

