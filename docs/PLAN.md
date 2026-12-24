# tgk: test gatekeeper

Local per-user server that limits how many test runs of each **group** execute
at once on a developer machine. One Rust binary, `tgk`, Linux + macOS, installed
with Homebrew.

```
tgk server [--headless]                  # queue owner; TUI unless --headless or no TTY
tgk --group e2e-chrome [--json] [--wait-timeout 10m] [--] make e2e
tgk status [--group g] [--json]
tgk config list|get <key>|set <key> <value> [--json]
tgk kick <entry-id> [--json]
tgk move <entry-id> --to <N> [--json]
tgk suggestions [list|accept <id>|dismiss <id>] [--json]
```

## Architecture

- **Single process.** `tgk server` owns queues and renders the TUI in the same
  process. `--headless` (or stdout not a TTY) skips the TUI and logs to stderr.
  Not meant for CI.
- **The TUI is a socket client.** It reads a `dashboard` snapshot and sends the
  same requests as the CLI, so it behaves identically in the server process and
  when attached. Interactive `tgk server` while a server already answers on the
  socket opens an attached dashboard (footer badge `attached`); quitting it
  never affects the server, and it reconnects if the server restarts.
- **Transport.** Unix domain socket, perms `0600`, dir `0700`. NDJSON messages.
  Every connection starts with `hello{proto:1}`.
- **Stack.** Server: tokio `current_thread`, ratatui, rusqlite (bundled), sysinfo.
  CLI paths use blocking std I/O (no async runtime started).
- **Paths.** `TGK_HOME` overrides everything (`$TGK_HOME/state.db`,
  `$TGK_HOME/tgk.sock`). Otherwise:
  - Linux DB: `$XDG_STATE_HOME/tgk/state.db` (default `~/.local/state`);
    socket `$XDG_RUNTIME_DIR/tgk/tgk.sock`, falling back to the DB dir.
  - macOS: `~/Library/Application Support/tgk/{state.db,tgk.sock}`.
- **One server per OS user.** `tgk server --headless` and `tgk server --daemon`
  (background, implies `--headless`, logs to `server.log` in the state dir) exit
  0 without doing anything if the socket answers; a dead socket file is replaced.
- **Background host.** `--daemon` runs in tmux (private socket `tmux.sock` in the state
  dir, so the user's tmux config, environment and `kill-server` don't apply), else in
  screen, else as a plain `setsid` process. A host that can't start falls through.
- **Shutdown.** `tgk shutdown` tells every connection (`shutting_down`) before closing.
  Entries stay in the DB for their CLIs to reclaim. Dashboards ask whether to restart:
  the one that ran the server re-executes `tgk server`, attached ones start a daemon.

## Run lifecycle

1. CLI connects. No server: exit **125** with "start `tgk server`".
2. CLI sends `enqueue{key: ULID, group, command, cwd, pid}`. Unknown group is
   created with `max = 1`.
3. Server keeps a strict FIFO per group (TUI/CLI can reorder or kick). It grants
   a slot when `running < max`. `max = 0` pauses the group.
4. CLI spawns the command itself: own process group, terminal foreground handed
   over (`tcsetpgrp`), env/cwd/stdio inherited. Reports `started{child_pid}`.
5. CLI forwards SIGINT/SIGTERM/SIGHUP to the child group; Ctrl-C while waiting
   dequeues and exits 130.
6. Lease = socket connection. Any CLI death frees the slot immediately.
7. Exit code passed through (signal → 128+n). Reserved codes:
   **124** wait timeout or group max-runtime exceeded, **125** tgk error,
   **126** kicked.

### Kick and timeouts

- Kick waiting: CLI exits 126. Kick running: CLI sends SIGTERM to the child
  group, SIGKILL after `server.kick_grace` (default 10s), exits 126.
- `--wait-timeout`: client gives up waiting, exits 124.
- `group.<g>.max_runtime`: server kicks the run as a runtime timeout (exit 124).
- Kick of an orphaned running entry (owner disconnected while server restarted):
  server signals the process group directly.

### Server restart and reconnect

- Live queue entries persist in SQLite. On startup they are restored as
  **orphans**, keeping order; they hold their slot / position for
  `server.reclaim_window` (default 30s), then are dropped.
- A connected CLI that loses the server retries with backoff for
  `cli.retry_window` (default 5m), then re-attaches with its ULID key.
  Running commands are never interrupted; a reattached running entry keeps its
  slot even if that briefly exceeds `max`. A waiting CLI whose window expires
  exits 125; a running one finishes untracked.
- A key already held by a live connection is rejected (125).

## Agent output

`--json`, or stderr not a TTY: NDJSON events on **stderr**; the command's own
stdout/stderr are untouched. Events on change plus a `waiting` tick every 5s:

```json
{"event":"queued","id":"01J…","group":"e2e","position":2,"running":1,"max":1,"waited_ms":0,"eta_ms":41000}
{"event":"waiting","id":"01J…","group":"e2e","position":1,"waited_ms":5003,"eta_ms":36000}
{"event":"started","id":"01J…","group":"e2e","waited_ms":38211,"child_pid":4242}
{"event":"exited","id":"01J…","group":"e2e","code":0,"run_ms":61002}
```

Other events: `reconnecting`, `reconnected`, `kicked`, `wait_timeout`,
`runtime_timeout`, `error`. `eta_ms` comes from the group's p50 run duration and
is omitted when there is no history. Human mode: one self-updating stderr line.

## Configuration (TUI and CLI share one path)

All settings are changed through a server call; the TUI uses the same keys.

| Key | Default | Notes |
| --- | --- | --- |
| `group.<g>.max` | 1 | 0 = paused |
| `group.<g>.max_runtime` | none | duration, `none` disables |
| `group.<g>.pinned` | false | `true` when `max` is deliberate: no suggestions |
| `server.reclaim_window` | 30s | orphan hold time after restart |
| `cli.retry_window` | 5m | sent to CLIs at hello |
| `server.kick_grace` | 10s | SIGTERM → SIGKILL |
| `server.retention` | 30d | history, audit and idle groups |

Durations: `1500ms`, `30s`, `5m`, `1h`, `2d`, plain number = seconds.
Server validates; invalid → 125. `set` on an unknown group creates it.
`--json` prints `{key, old, new}`.

Runtime actions with CLI parity: `kick`, `move`, `suggestions accept|dismiss`.
Entry ids come from `tgk status`.

**No permission gate** (same user, socket `0600`). Every change, from the TUI or
CLI, goes to an `audit` table (actor pid/cwd/cmdline, key, old, new, ts), shows
as a TUI toast, and appears in the TUI history overlay.

Groups are only ever edited (limits, runtime); they are created on first use and
pruned after `server.retention` without runs.

Future, not v1: `~/.config/tgk/config.yaml` seeding defaults when the DB is empty.

## Persistence (SQLite)

- `groups(name, max, max_runtime_ms, last_used_ms, pinned)`
- `settings(key, value)`
- `entries(id, grp, seq, command, cwd, cli_pid, child_pid, state, enqueued_ms, started_ms)` (live queue)
- `history(id, grp, command, cwd, enqueued_ms, started_ms, ended_ms, exit_code, outcome, avg_cpu, max_rss)`
  outcome ∈ ok, failed, kicked, wait_timeout, runtime_timeout, cancelled, lost
- `audit(ts_ms, actor, key, old, new)`

Pruned at startup and hourly by `server.retention`.

## Statistics and resources

Per group: limit, running, waiting, longest current wait, longest current run,
p50/p95 wait and run (history), timeouts (history window), average CPU% and RSS
per run. Resource sampling every 2s, only while something runs: each running
child's process tree (CPU, RSS) plus system-wide CPU, memory and swap.
Containers started via the Docker daemon only show up in system totals.

## Suggestions

Decided from up to 7 days of finished runs; rules, evidence and rollout are in
[suggestions-research.md](suggestions-research.md). Never auto-applied: accept or
dismiss from the TUI (`a`/`d`) or `tgk suggestions accept|dismiss <id>`. The advisor's
state (pending, dismissed, evidence clock) is one JSON row in `advisor`, so restarts
don't forget it; `suggestion_log` keeps what happened (`tgk suggestions log`).

## TUI

Single dashboard, terminal default background, ANSI named colors, status always
carried by text as well as color.

```
┌ Groups ─────────────────────────────────────────────┐┌ System ───────────┐
│ GROUP        MAX RUN WAIT LONG-WAIT LONG-RUN CPU RSS ││ CPU  ████░░ 42%   │
│▶e2e-chrome     2   2    3     1m12s    4m01s 180% 1G ││ MEM  ██████ 71%   │
│ heavy      PAUSED  0    1        8s        -   -   - │├ Suggestions ──────┤
└──────────────────────────────────────────────────────┘│ #3 e2e-chrome 2→3 │
┌ e2e-chrome entries ─────────────────────────────────┐│ low CPU, waiters  │
│ ID   STATE  PID   WAITED RUNNING CWD     COMMAND    ││ [a]ccept [d]ismiss│
└──────────────────────────────────────────────────────┘└───────────────────┘
 ↑↓ group  tab entries  +/- max  r runtime  k kick  [/] move  s settings  h history  ? help  q quit
```

Destructive actions (kick) ask for confirmation; Esc closes any overlay; toasts
auto-dismiss after 4s.

Built from ratatui widgets: `Table` (groups, entries, history, help), `List`
(suggestions, settings), `LineGauge` (CPU/memory), `Chart` (5-minute load),
`Scrollbar`, and `Clear` + `Block` popups. Terminals 140+ columns wide get a
sidebar; narrower ones stack system load and suggestions underneath. Honors
`NO_COLOR`.

## Distribution

Repository `heynemann/tgk-rs`. Own tap `heynemann/homebrew-tap`; cargo-dist
(`dist-workspace.toml`, `.github/workflows/release.yml`) builds prebuilt
binaries on `v*` tags for macOS arm64/x86_64 and Linux x86_64/arm64 (musl) and
pushes the `tgk` formula (needs the `HOMEBREW_TAP_TOKEN` secret).
Release profile: LTO, one codegen unit, stripped.

## Development standards

- Formatting: stock `rustfmt` (`make fmt`, CI runs `make fmt-check`).
- Linting: clippy `all` + `pedantic` with `-D warnings` (`make lint`). Lint
  suppressions only when unavoidable; no `#[allow]` today. Unsafe blocks carry
  `// SAFETY:` notes; otherwise code is written to need no comments.
- Testing: unit tests next to the code, end-to-end tests in `tests/cli.rs`
  driving a real headless server (`make test`), on Linux and macOS in CI.
- Supply chain: `cargo deny` (`make deny`).
- `make check` runs all of the above.
