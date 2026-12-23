---
name: tgk
description: Use when running tests, benchmarks or other heavy commands on a machine that has tgk (test gatekeeper), or when asked about tgk queues, limits or settings. Covers wrapping a command with `tgk --group`, following its queue events, starting a missing server, and changing tgk config on request.
---

# tgk

tgk limits how many runs of each **group** (e2e-chrome, docker-integration, bench…) execute at once on this machine. A wrapped command waits in a FIFO queue for a slot, then runs exactly as it would unwrapped: same cwd, env, stdout and exit code. Other agents and the user share these queues, so a wait is the machine being busy, not a failure.

## Run a command through tgk

1. **Check for tgk.** Run `command -v tgk`. If it is missing, run the command as you normally would; the rest of this skill does not apply.
2. **Decide whether to wrap.** Wrap heavy work: browser/E2E suites, Docker or compose-backed integration tests, benchmarks, full test suites, big builds. Run quick checks (lint, typecheck, a single fast unit test) directly unless the project says to wrap them too.
3. **Pick the group** that matches the user's situation, in this order:
   1. A group the project names: look in `AGENTS.md`, `CLAUDE.md`, `README`, `Makefile`, `package.json` scripts or CI config for `tgk --group`.
   2. An existing group from `tgk status --json` (`.groups[].name`) for the same kind of load: browser E2E, Docker-backed integration, benchmarks, and so on. Reusing one keeps runs sharing the limit the user already tuned.
   3. Otherwise a new descriptive slug (lowercase letters, digits, `-`, `_`), e.g. `e2e-chrome`, `docker-integration`, `bench-backend`. Tell the user you created it and that new groups start at a limit of 1.
4. **Run it**, always with `--json` and `--` before the command:

   ```sh
   tgk --group e2e-chrome --json -- make e2e
   tgk --group docker-integration --json --wait-timeout 20m -- go test ./integration/...
   ```

   Add `--wait-timeout <dur>` (`30s`, `10m`, `1h`) only when the user gave you a time budget.
5. **Follow the events.** tgk writes one JSON object per line to **stderr**; the command's own output passes through untouched. Every event has `event`, `id`, `group` and `ts`.

   | `event` | Fields | What to do |
   | --- | --- | --- |
   | `queued` / `position` | `position`, `running`, `max`, `waited_ms`, `eta_ms` | Waiting. Tell the user the position and ETA if they're waiting on you. `max: 0` means the group is paused. Absent when a slot is free: `started` comes first. |
   | `waiting` | same, every 5 s | Still waiting. Keep going; the run keeps its place. |
   | `started` | `waited_ms`, `child_pid` | Your command is running now. |
   | `exited` | `code`, `run_ms` | Done. tgk exits with this same code. |
   | `kicked` / `runtime_timeout` | `grace_ms` | Someone kicked the run, or it exceeded the group's max runtime. It is being stopped. |
   | `reconnecting` / `reconnected` | | The server restarted. Keep waiting; the run keeps its place. |
   | `untracked` | `message` | The server stayed away; your command keeps running unmanaged. |
   | `wait_timeout` / `cancelled` / `error` | `message` on error | The run ended before starting. |

   Waiting is the normal case on a busy machine. Let it wait. Starting the same command again in parallel only adds a second entry at the back of the queue.
6. **Read the exit code.** The command's own code passes through unchanged (a signal becomes 128+n). tgk reserves three:

   | Code | Meaning | Next step |
   | --- | --- | --- |
   | `124` | `--wait-timeout` ran out, or the run hit the group's `max_runtime` | Tell the user which (check for a `wait_timeout` or `runtime_timeout` event). |
   | `125` | tgk error: no server, invalid group, bad arguments | Read the `error` event. No server: see below. |
   | `126` | Kicked by the user or another agent | Report it. Rerun only if the user asks. |

   The step is complete when you have the exit code and have reported the command's result as you would without tgk.

## No server running

Any tgk command (`tgk status` in step 3 included) exiting `125` with "no tgk server running" means the server isn't up. Start one in the background, then continue where you were:

```sh
tgk server --daemon
```

It returns once the server accepts connections, and exits 0 without doing anything if a server is already running, so it is always safe to call. Leave the server running when you finish; other agents and the user rely on it. Tell the user you started it and that `tgk server` in a terminal opens a dashboard attached to it. If `--daemon` fails, report its message (it names the log file) instead of running the command without tgk.

## Shared state: only when the user asks

Limits, kicks, queue order, suggestions and the server itself affect every agent and person on this machine. You MUST change them only when the user asks: no kicking or moving other runs, no limit changes, no accepting suggestions, no `tgk shutdown` on your own initiative. Mention relevant suggestions (`tgk suggestions --json`) to the user and let them decide.

When the user does ask, or wants to know what tgk is doing, read [`references/admin.md`](references/admin.md) for `tgk status`, `tgk config`, `kick`, `move`, `suggestions` and `shutdown`. If they describe a group loosely ("the browser tests"), resolve it with step 3's order; when two groups fit equally, ask which one before changing anything.
