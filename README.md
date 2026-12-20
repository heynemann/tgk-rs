<div align="center">

# tgk

**A traffic light for the test runs on your laptop.**

Your machine runs out of CPU, memory and ports long before your agents and terminals run out of ideas. Six Chrome E2E suites, three Docker integration stacks and a benchmark all at once give you flaky failures, swapping and meaningless numbers.

`tgk` puts a per-group concurrency limit in front of any command. Runs over the limit wait their turn in a queue, and you see where they stand.

[![CI](https://github.com/heynemann/tgk-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/heynemann/tgk-rs/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux-blue)
![License](https://img.shields.io/badge/license-MIT-green)

</div>

```console
$ tgk --group e2e-chrome make e2e
tgk: e2e-chrome · #2 in queue · 2/2 running · waited 41s · eta ~1m12s
```

- **Works with any command.** Prefix it with `tgk --group <name>`; nothing else in your setup changes.
- **You choose the groups.** `e2e-chrome`, `docker-integration`, `heavy`, `bench-backend`: each one gets its own limit.
- **Built for agents too.** `--json` emits NDJSON progress events, and every setting can be changed from the CLI.
- **A live dashboard.** Queues, wait and run times, CPU and memory per group, timeouts, and suggestions to raise or lower each limit.
- **Small and fast.** A single Rust binary of about 4 MB. The server idles at 0% CPU and about 7 MB of memory.
- **Restart-safe.** Queues live in SQLite. If the server restarts, running commands keep running and waiting ones keep their place.

---

## Install

```sh
brew install heynemann/tap/tgk
```

<details>
<summary>Other ways</summary>

```sh
# Prebuilt binary (macOS arm64/x86_64, Linux arm64/x86_64)
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/heynemann/tgk-rs/releases/latest/download/tgk-installer.sh | sh

# From source (Rust 1.88+)
cargo install --git https://github.com/heynemann/tgk-rs --locked
```

</details>

## Quick start

**1. Start the server** in a terminal you keep open. It shows the dashboard:

```sh
tgk server
```

**2. Prefix your commands** with a group. Everything after the flags is your command, unchanged:

```sh
tgk --group e2e-chrome make e2e
tgk --group docker-integration go test ./integration/...
tgk --group bench-backend -- ./scripts/bench.sh --iterations 50
```

A new group starts with a limit of **1**. Raise it in the dashboard with `+`, or from the CLI:

```sh
tgk config set group.e2e-chrome.max 3
```

That's it. Runs over the limit wait in line, and you see your position, how long you've waited and an estimate of the time left.

## The dashboard

```text
┌ Groups ─────────────────────────────────────────────────────────────────┐┌ System ──────────────────────┐
│  GROUP          MAX    RUN  WAIT  LONG WAIT LONG RUN  CPU/RUN  RSS/RUN  ││CPU  ██████████████░░░░  71%  │
│▶ e2e-chrome     2      2    2     41s       3m02s     180%     1.2G     ││MEM  ███████░░░░░░░░░░░  38%  │
│  docker-int     1      1    0     -         58s       65%      640M     ││SWAP 0K                       │
│  heavy          PAUSED 0    1     12s       -         -        -        ││10 cores · 32.0G RAM          │
└─────────────────────────────────────────────────────────────────────────┘└──────────────────────────────┘
┌ e2e-chrome entries ─────────────────────────────────────────────────────┐┌ Suggestions ─────────────────┐
│  STATE   ID       PID     WAITED  RUNNING CPU   RSS    COMMAND          ││▶ #3 docker-int 1 → 2 (▲ more)│
│▶ RUN     7QK2M9TA 48211   0ms     3m02s   190%  1.3G   make e2e         ││    runs waited while CPU 38% │
│  RUN     X4VZ81CE 48302   12s     1m40s   170%  1.1G   make e2e         ││    and memory 31% headroom   │
│  #1 WAIT B8N0QH2P 48517   41s     -       -     -      make e2e-smoke   ││                              │
│  #2 WAIT JD3MX6WR 48602   9s      -       -     -      make e2e         ││[a] accept  [d] dismiss       │
└─────────────────────────────────────────────────────────────────────────┘└──────────────────────────────┘
 ↑↓ select  tab pane  +/- max  r runtime  x kick  [ ] move  s settings  h history  ? help  q quit
```

| Key | Action |
| --- | --- |
| `↑` `↓` / `j` `k` | Select a group or an entry |
| `tab` / `←` `→` | Switch between the groups and entries panes |
| `+` / `-` | Raise or lower the selected group's limit (`0` pauses the group) |
| `r` | Set the selected group's maximum runtime |
| `x` | Kick the selected entry (asks first) |
| `[` / `]` | Move a waiting entry up or down the queue |
| `a` / `d` / `n` | Accept, dismiss, or go to the next suggestion |
| `s` | Server settings |
| `h` | Change history, including changes made from the CLI by agents |
| `q` | Quit. Queues are kept, and CLIs reconnect when the server comes back |

Run `tgk server --headless` (or start it without a TTY) for a plain log instead of the dashboard.

## For agents and scripts

With `--json`, or whenever stderr is not a terminal, `tgk` writes one JSON event per line to **stderr**. Your command's own stdout and stderr pass through untouched.

```console
$ tgk --group e2e-chrome --json make e2e
{"event":"queued","id":"01JF…","group":"e2e-chrome","position":2,"running":2,"max":2,"waited_ms":0,"eta_ms":72000,"ts":1766…}
{"event":"waiting","id":"01JF…","group":"e2e-chrome","position":1,"running":2,"max":2,"waited_ms":5004,"eta_ms":31000,"ts":1766…}
{"event":"started","id":"01JF…","group":"e2e-chrome","waited_ms":38211,"child_pid":48517,"ts":1766…}
…your command's output…
{"event":"exited","id":"01JF…","group":"e2e-chrome","code":0,"run_ms":61002,"ts":1766…}
```

| Event | When |
| --- | --- |
| `queued` | First position report |
| `position` | Your position, the group's limit or its running count changed |
| `waiting` | Heartbeat every 5 s while you wait, with `waited_ms` and `eta_ms` |
| `started` | Your command was launched (`child_pid`) |
| `exited` | Your command finished (`code`, `run_ms`) |
| `kicked` / `runtime_timeout` | Someone kicked the run, or it passed the group's `max_runtime` |
| `wait_timeout` | `--wait-timeout` ran out |
| `reconnecting` / `reconnected` / `untracked` | The server went away and came back, or stayed away while your command keeps running |
| `cancelled` / `error` | You were signalled while waiting, or something went wrong (`message`) |

`eta_ms` is estimated from the group's median run time over its history. It is left out until there is history.

### Exit codes

`tgk` passes your command's exit code through unchanged (a signal becomes `128 + n`). It reserves three codes of its own:

| Code | Meaning |
| --- | --- |
| `124` | Timed out: `--wait-timeout` ran out, or the run passed the group's `max_runtime` |
| `125` | tgk error: no server running, bad arguments, invalid group |
| `126` | Kicked from the dashboard or with `tgk kick` |

### Everything is scriptable

Anything you can do in the dashboard, you can do from the CLI. Every command accepts `--json`.

```sh
tgk status [--group <name>] [--json]       # groups, limits, running and waiting entries
tgk config list | get <key> | set <key> <value>
tgk kick <entry-id>                         # remove a waiting run, or stop a running one
tgk move <entry-id> --to 1                  # reorder the queue
tgk suggestions [accept <id> | dismiss <id>]
```

Every change, from the dashboard or the CLI, is written to an audit log with who made it (pid, command line, cwd). It pops up as a toast in the dashboard and appears in the history view (`h`).

## Configuration

| Key | Default | What it does |
| --- | --- | --- |
| `group.<name>.max` | `1` | Concurrent runs allowed in the group. `0` pauses it: runs queue up but none start. |
| `group.<name>.max_runtime` | `none` | Stop runs that take longer than this, e.g. `30m` |
| `server.kick_grace` | `10s` | How long a kicked or timed-out run gets after SIGTERM before SIGKILL |
| `server.reclaim_window` | `30s` | After a server restart, how long queue entries wait for their CLI to reattach |
| `cli.retry_window` | `5m` | How long a CLI keeps trying to reach a server that went away |
| `server.retention` | `30d` | History, audit log and idle groups older than this are pruned |

Durations accept `1500ms`, `30s`, `5m`, `1h` and `2d`; a bare number means seconds. Group names use lowercase letters, digits, `-` and `_`.

## How it works

```mermaid
sequenceDiagram
    participant You as tgk --group e2e make e2e
    participant S as tgk server
    participant C as make e2e
    You->>S: enqueue (unix socket)
    S-->>You: position 2 · eta 1m12s
    S-->>You: granted
    You->>C: spawn (own process group, owns the terminal)
    You->>S: started (child pid)
    Note over S: samples CPU and memory of the process tree
    C-->>You: exit code
    You->>S: exited
    You-->>You: exit with the same code
```

- **The CLI runs your command, not the server.** Your environment, working directory, terminal, stdin and exit code behave exactly as if you had run it yourself. Ctrl-C and Ctrl-Z work as usual.
- **A slot belongs to a connection.** If the CLI dies in any way, even `kill -9`, the kernel closes its socket and the slot is freed at once. No heartbeats, no stale locks.
- **Kicks stop the whole tree.** Each command runs in its own process group, so `make`'s children and grandchildren get the signal too.
- **Restart-safe.** Queue entries persist in SQLite. If the server restarts, running commands are never interrupted: CLIs reconnect and reattach with their id, and waiting runs keep their place in line.
- **Suggestions, never surprises.** Every 30 s the server looks at the last 5 minutes of system load:
  - raise a limit by 1 when runs waited while CPU and memory had headroom;
  - lower one by 1 when the machine is overloaded or swapping.

  Nothing changes until you accept a suggestion.

<details>
<summary>Where things live</summary>

| | Linux | macOS |
| --- | --- | --- |
| Database | `$XDG_STATE_HOME/tgk/state.db` (`~/.local/state/tgk`) | `~/Library/Application Support/tgk/state.db` |
| Socket | `$XDG_RUNTIME_DIR/tgk/tgk.sock` | `~/Library/Application Support/tgk/tgk.sock` |

Set `TGK_HOME` to put both in one directory. The socket is only accessible to your user (`0600`), and there is one server per user.

</details>

## FAQ

**Do I need to change my test scripts?**
No. `tgk` wraps the command; your Makefile, `package.json` scripts or agent prompts just add the prefix.

**What happens if the server isn't running?**
New `tgk --group …` calls fail fast with exit code `125` and tell you to run `tgk server`, so a missing server never goes unnoticed.

**Does it measure Docker containers?**
Per-run CPU and memory cover your command's own process tree. Containers run inside the Docker daemon, so they only show up in the system-wide numbers. The suggestions use the system-wide numbers.

**Is it for CI?**
No. CI runners already have concurrency controls. `tgk` is for the one machine where humans, editors and agents all compete for the same CPU: yours.

## Development

```sh
make check   # rustfmt check, clippy pedantic (-D warnings), tests, cargo deny
make test    # unit tests + end-to-end tests against a real headless server
make lint
make fmt
```

The design is written up in [`docs/PLAN.md`](docs/PLAN.md). Releases are built by [cargo-dist](https://opensource.axo.dev/cargo-dist/) when a `v*` tag is pushed.

## License

[MIT](LICENSE) © Bernardo Heynemann
