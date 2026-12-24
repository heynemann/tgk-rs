<h1 align="center">
  <img src="docs/img/tgk.svg" alt="tgk — Test Gatekeeper" width="190">
</h1>

<p align="center"><strong>Limit concurrent test runs across terminals and coding agents on your machine.</strong></p>

<p align="center">
  <a href="https://github.com/heynemann/tgk-rs/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/heynemann/tgk-rs?style=flat-square&amp;logo=github&amp;labelColor=243144&amp;color=087f69"></a>
  <a href="https://github.com/heynemann/tgk-rs/actions/workflows/ci.yml"><img alt="CI on main" src="https://img.shields.io/github/actions/workflow/status/heynemann/tgk-rs/ci.yml?branch=main&amp;style=flat-square&amp;label=CI&amp;logo=githubactions&amp;logoColor=white&amp;labelColor=243144"></a>
  <a href="#install"><img alt="Install with Homebrew" src="https://img.shields.io/badge/Homebrew-tgk-b45309?style=flat-square&amp;logo=homebrew&amp;logoColor=white&amp;labelColor=243144"></a>
  <a href="#install"><img alt="macOS and Linux" src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux-086b95?style=flat-square&amp;labelColor=243144"></a>
  <a href="Cargo.toml"><img alt="Rust 1.88 or newer" src="https://img.shields.io/badge/Rust-1.88%2B-b5442b?style=flat-square&amp;logo=rust&amp;labelColor=243144"></a>
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-6854ab?style=flat-square&amp;labelColor=243144"></a>
</p>

<p align="center">
  <a href="#install"><kbd>📦 Install</kbd></a>
  <a href="#quick-start"><kbd>🚦 Quick start</kbd></a>
  <a href="#examples"><kbd>🧪 Examples</kbd></a>
  <a href="#the-dashboard"><kbd>📊 Dashboard</kbd></a>
  <a href="#for-agents-and-scripts"><kbd>🤖 Agents</kbd></a>
  <a href="#configuration"><kbd>🔧 Configuration</kbd></a>
</p>

Two agents start browser tests while you're running the same suite. All three compete for memory, CPU and ports. Prefix each command with `tgk --group e2e-chrome` and they share one queue, even across different projects.

**You choose how many run at once.** The rest wait in order. Your command still runs in your terminal, with its usual environment, output and exit code.

<p align="center">
  <img src="docs/img/queue.png" width="640" alt="Two terminals sharing the demo group: sleep holds the only slot, so echo is first in line and has waited two seconds.">
</p>

## Install

With **Homebrew** on macOS or Linux:

```sh
brew install heynemann/tap/tgk
```

<details>
<summary>Prebuilt binaries or a source install</summary>

Download a binary for macOS or Linux (arm64 or x86_64) from the [latest release](https://github.com/heynemann/tgk-rs/releases/latest), or use the installer:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/heynemann/tgk-rs/releases/latest/download/tgk-installer.sh | sh
```

To build from source with Rust 1.88 or newer:

```sh
cargo install --git https://github.com/heynemann/tgk-rs --locked
```

</details>

## Quick start

Open two terminals side by side. You don't need a test project or a configuration file.

**Terminal 1** — start the server in the background, then hold the only slot in a new group for ten seconds:

```sh
tgk server --daemon
tgk --group demo -- sleep 10
```

**Terminal 2** — while `sleep` is still running, join the same group:

```sh
tgk --group demo -- echo "My turn"
```

You'll see `#1 in queue` until `sleep` finishes. Then `My turn` prints. If it prints immediately, run the two commands closer together.

New groups start with **one slot**. To let two browser suites run side by side, set the limit once and wrap your usual command:

```sh
tgk config set group.e2e-chrome.max 2
tgk --group e2e-chrome -- make e2e
```

The third run waits. Use `tgk status` for a snapshot or `tgk server` to open the [live dashboard](#the-dashboard).

## Examples

**Choose a group by what the commands compete for.** If two projects need the same database port, give them the same group. Different groups have independent limits, so a busy browser queue won't hold up a database test.

| Goal | Command |
| --- | --- |
| Share the browser limit with another project | `tgk --group e2e-chrome -- npx playwright test` |
| Run one Docker integration suite at a time | `tgk --group docker-integration -- go test ./integration/...` |
| Keep benchmarks from overlapping each other | `tgk --group bench -- cargo bench` |
| Give up after five minutes **in the queue** | `tgk --group e2e-chrome --wait-timeout 5m -- make e2e` |
| Stop browser runs after 30 minutes **of execution** | `tgk config set group.e2e-chrome.max_runtime 30m` |

Put `tgk` options before `--` and your command and its arguments after it. Only wrapped commands count toward a limit.

### Pause and resume a queue

Set the limit to `0` to stop new runs from starting. Running commands finish normally. Restore the limit to resume the queue.

```sh
tgk config set group.e2e-chrome.max 0
tgk status --group e2e-chrome
```

```sh
tgk config set group.e2e-chrome.max 2
```

> [!TIP]
> Limits are shared across terminals and agents using the same server. Check `tgk status` before creating a new group or changing an existing limit.

## The dashboard

Run `tgk server` in a terminal. It starts a server if needed or attaches to the one already running.

<p align="center"><img alt="tgk dashboard: two Chrome suites running, two waiting, a paused group, CPU and memory history, and a suggestion to raise the Chrome limit from two to three." src="docs/img/dashboard.png" width="900"></p>

In the selected `e2e-chrome` row, **MAX 2**, **RUN 2** and **WAIT 2** mean both slots are full and two runs are waiting. Press `+` to let the next run start, or leave the limit alone. Suggestions never change a limit without your approval.

| Key | Action |
| --- | --- |
| `↑` `↓` or `j` `k` | Select a group or entry |
| `Tab` or `←` `→` | Switch between groups and entries |
| `+` `-` | Raise or lower the selected group's limit (`0` pauses it) |
| `r` | Set the group's maximum runtime |
| `p` | Pin or unpin the group's limit, so tgk never suggests changing it |
| `x` | Remove a waiting entry or stop a running one, with confirmation |
| `[` `]` | Move a waiting entry up or down |
| `a` `d` `n` | Accept, dismiss or skip to the next suggestion |
| `s` `h` | Open server settings or change history |
| `?` `Esc` | Show help or close a dialog |
| `q` | Quit the dashboard |

**Quitting an attached dashboard leaves the server running.** If the dashboard started the server itself, `q` stops it. Running commands continue, and clients try to reconnect when you restart the server.

To stop the server from anywhere, run `tgk shutdown`. Every open dashboard then asks whether to restart it: `y` starts it again, `n` closes the dashboard.

<details>
<summary>Background mode, logs and terminal settings</summary>

- `tgk server --daemon` starts a background server and returns once it accepts connections. It keeps running when you close the terminal: inside `tmux` or `screen` if one is installed, otherwise as a detached process. Logs go to `server.log` next to the database.
- `tgk shutdown` stops the server, whether it runs in the background or in another terminal, and does nothing if there isn't one. Queues are saved, so `tgk shutdown && tgk server --daemon` restarts it, for example after an upgrade.
- `tgk server --headless` stays in the foreground and logs to stderr. Without a TTY, `tgk server` also runs without a dashboard.
- Both `--daemon` and `--headless` exit successfully if the server is already running. An attached dashboard reconnects automatically once the server is back.
- At 140 columns or wider, system load and suggestions move to a sidebar. Set [`NO_COLOR`](https://no-color.org) to disable colors.

</details>

## For agents and scripts

Install the [tgk skill](skills/tgk/SKILL.md) for Claude Code, Codex, Cursor, OpenCode or another [supported agent](https://github.com/vercel-labs/skills):

```sh
npx skills add heynemann/tgk-rs
```

The skill tells agents to reuse existing groups, follow queued runs instead of retrying them, and leave shared limits alone unless you ask.

### Read progress as JSON

```sh
tgk --group demo --json -- echo "My turn"
```

`tgk` writes one JSON event per line to **stderr** when you pass `--json` or when stderr isn't a terminal. Your command's stdout and stderr pass through unchanged, so its own stderr can appear alongside the events.

<details>
<summary>Sample events and field reference</summary>

With a free slot, the first event is `started`. The command prints `My turn` on stdout. On stderr you'll see:

```jsonl
{"child_pid":40889,"event":"started","group":"demo","id":"01MAACH5ACZR2779RFYXVZ3J1F","ts":1797792503118,"waited_ms":1}
{"code":0,"event":"exited","group":"demo","id":"01MAACH5ACZR2779RFYXVZ3J1F","run_ms":100,"ts":1797792503218}
```

| Event | Meaning |
| --- | --- |
| `queued` | First queue report: `position`, `running`, `max`, `waited_ms` |
| `position` | Position, limit or running count changed |
| `waiting` | Progress update every five seconds while waiting |
| `started` | Command launched (`child_pid`, `waited_ms`) |
| `exited` | Command finished (`code`, `run_ms`) |
| `kicked` / `runtime_timeout` | Run removed or stopped, or the group's `max_runtime` elapsed |
| `wait_timeout` | `--wait-timeout` elapsed before the run could start |
| `reconnecting` / `reconnected` | Server connection lost or restored |
| `untracked` | Server stayed unavailable; the command continues unmanaged |
| `cancelled` / `error` | Signalled while waiting, or an error occurred (`message` on error) |

Queue reports include `eta_ms` once the group has enough run history to estimate the wait from its median runtime.

</details>

### Exit codes

`tgk` passes through the command's exit code (`128 + n` for signal `n`). It also uses these codes for its own outcomes:

| Code | Meaning |
| --- | --- |
| `124` | Queue wait or runtime limit exceeded |
| `125` | No server, invalid group or other `tgk` error |
| `126` | Removed or stopped from the dashboard or with `tgk kick` |

### Manage queues from the CLI

Admin commands accept `--json` and return a single JSON object on **stdout**. Use `tgk status` to find an entry ID and `tgk suggestions` to find a suggestion ID.

```sh
tgk status --group e2e-chrome --json
tgk config list
tgk config get group.e2e-chrome.max
tgk suggestions
```

| Action | Command |
| --- | --- |
| Move a waiting run to the front | `tgk move <entry-id> --to 1` |
| Remove a waiting run or stop a running one | `tgk kick <entry-id>` |
| Apply a suggested limit | `tgk suggestions accept <id>` |
| Dismiss a suggestion | `tgk suggestions dismiss <id>` |
| See past suggestions and what became of them | `tgk suggestions log` |

Press `h` in the dashboard to see changes made there or from the CLI, including the process ID, command line and working directory. See the [admin reference](skills/tgk/references/admin.md) for JSON fields and examples.

## Configuration

Use `tgk config set <key> <value>`. Setting a limit creates the group if it doesn't exist. Group names are 1–64 characters long. Start with `a`–`z` or `0`–`9`; after that, `-` and `_` are also allowed.

| Key | Default | What it controls |
| --- | --- | --- |
| `group.<name>.max` | `1` | Concurrent runs allowed; `0` pauses new starts |
| `group.<name>.max_runtime` | `none` | Time a command can run before it's stopped |
| `group.<name>.pinned` | `false` | `true` if the limit is deliberate, such as 1 for benchmarks: tgk never suggests changing it |
| `server.kick_grace` | `10s` | Time between SIGTERM and SIGKILL for kicks and timeouts |
| `server.reclaim_window` | `30s` | Time for a client to reclaim its entry after a server restart |
| `cli.retry_window` | `5m` | How long a client tries to reconnect |
| `server.retention` | `30d` | How long to keep history, audit logs and idle groups |

Durations accept `1500ms`, `30s`, `5m`, `1h` and `2d`. A bare number means seconds.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/how-it-works-dark.svg">
  <img alt="The CLI queues with the server, waits for a slot, launches the command locally, reports its result and returns the command's exit code." src="docs/img/how-it-works-light.svg" width="660">
</picture>

- **The CLI runs your command.** Your working directory, environment, stdin and terminal stay the same. Ctrl-C and Ctrl-Z work as usual.
- **A connection holds a slot.** If the CLI dies, the kernel closes its socket and the server frees the slot. No stale lock files.
- **Kicks target the process group.** Children and grandchildren in that group get the signal too.
- **Queues survive restarts.** The server stores entries in SQLite. Clients reconnect with their entry IDs to reclaim running slots and queue positions within the reclaim window.
- **Suggestions come from your own runs.** The server looks at up to seven days of finished runs and suggests a higher limit when runs keep waiting and one more should fit in memory, or a lower one when overlapping runs hit memory pressure, slow each other down or fail more. The evidence has to hold for two hours first; only memory that keeps stalling is reported sooner. A dismissed suggestion stays away for a day, then three, then seven, unless its evidence doubles or you change the limit. Pin a group to get none.

<details>
<summary>Database and socket locations</summary>

| | Linux | macOS |
| --- | --- | --- |
| Database | `$XDG_STATE_HOME/tgk/state.db` | `~/Library/Application Support/tgk/state.db` |
| Socket | `$XDG_RUNTIME_DIR/tgk/tgk.sock` | `~/Library/Application Support/tgk/tgk.sock` |

On Linux, the state directory defaults to `~/.local/state/tgk`. If `XDG_RUNTIME_DIR` is unset, the socket lives next to the database. Set `TGK_HOME` for both the server and clients to put both files in a directory of your choice. The socket is private to your user (`0600`).

</details>

## FAQ

**Do I need to change my test scripts?** No. Add the prefix where you invoke the command. The test runner doesn't need to know about `tgk`.

**What if the server isn't running?** New runs fail immediately with code `125`. Run `tgk server --daemon` and retry.

**Does it measure Docker containers?** Per-run CPU and memory cover your command's process tree. Containers run under the Docker daemon, so their load appears only in the system-wide numbers used for suggestions.

**Is this for CI?** `tgk` is for local work. Use your CI provider's concurrency controls to coordinate jobs across runners.

## Development

```sh
make check   # formatting, Clippy, tests and cargo-deny
make test    # unit and end-to-end tests against a real headless server
make lint
make fmt
```

See the [design notes](docs/PLAN.md). [cargo-dist](https://axodotdev.github.io/cargo-dist/) builds releases when a `v*` tag is pushed.

## License

[MIT](LICENSE) © Bernardo Heynemann
