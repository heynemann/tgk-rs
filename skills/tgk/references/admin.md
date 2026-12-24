# tgk admin commands

Every command talks to the running server and accepts `--json` (one JSON object on stdout). Failures exit `125`; with `--json` they print `{"error": "..."}`. Every change is written to the server's audit log under your process (pid, command line, cwd) and shows in the user's dashboard.

## Inspect: `tgk status [--group <name>] --json`

```json
{"groups": [{
  "name": "e2e-chrome", "max": 2, "max_runtime_ms": null, "pinned": false,
  "running": 2, "waiting": 1,
  "longest_wait_ms": 41000, "longest_run_ms": 182000,
  "avg_cpu": 180.0, "avg_rss": 1288490188, "timeouts": 0,
  "p50_wait_ms": 12000, "p95_wait_ms": 64000, "p50_run_ms": 95000, "p95_run_ms": 140000,
  "entries": [{
    "id": "01JF…", "running": false, "position": 1,
    "cli_pid": 48517, "child_pid": null, "cwd": "/home/me/acme", "command": "make e2e",
    "waited_ms": 41000, "run_ms": null, "disconnected": false, "cpu": null, "rss": null
  }]
}]}
```

- `max: 0` means the group is paused.
- `avg_cpu` and `cpu` are percent of one core; `avg_rss`/`rss` are bytes.
- `disconnected: true` marks an entry whose CLI hasn't reattached since a server restart.
- Entry `id` is what `kick` and `move` take.

## Settings: `tgk config list | get <key> | set <key> <value>`

| Key | Default | Value |
| --- | --- | --- |
| `group.<name>.max` | `1` | whole number; `0` pauses the group |
| `group.<name>.max_runtime` | `none` | duration, or `none` |
| `group.<name>.pinned` | `false` | `true` or `false`; a pinned group gets no suggestions |
| `server.kick_grace` | `10s` | SIGTERM to SIGKILL delay for kicks and timeouts |
| `server.reclaim_window` | `30s` | how long restored entries wait for their CLI after a restart |
| `cli.retry_window` | `5m` | how long a CLI keeps retrying a vanished server |
| `server.retention` | `30d` | history, audit log and idle groups older than this are pruned |

Durations: `1500ms`, `30s`, `5m`, `1h`, `2d`; a bare number is seconds. `set` on an unknown group creates it. `config set --json` prints `{"key", "old", "new"}`.

```sh
tgk config set group.e2e-chrome.max 3 --json
tgk config set group.heavy.max_runtime 30m
tgk config get group.e2e-chrome.max
```

## Queue actions

```sh
tgk kick <entry-id> --json        # {"message": ...}; waiting: removed (its CLI exits 126); running: SIGTERM, then SIGKILL after kick_grace
tgk move <entry-id> --to 1 --json # {"message": ...}; reorder a waiting entry; 1 = next to start
```

## Stop or restart the server

```sh
tgk shutdown --json                        # {"message": ...}; exits 0 without a server too
tgk shutdown && tgk server --daemon        # restart, e.g. after an upgrade
```

Running commands keep going, and queued ones keep their place if a server is back within `cli.retry_window`. Open dashboards ask their user whether to restart it.

## Suggestions

The server decides from finished runs over the last 7 days: queueing, whether one more run fits in memory, slowdown per extra run, failures that only happen while runs overlap, and memory stalls. It never changes a limit itself.

```sh
tgk suggestions --json            # {"items": [{"id", "group", "kind", "from", "to", "reason", "created_ms"}]}
tgk suggestions accept <id> --json   # sets the group's max to `to`
tgk suggestions dismiss <id> --json  # stays away 1d, then 3d, then 7d, unless its evidence doubles or max changes
```

`kind` is `increase`, `trial` (one more should fit, but whether it helps isn't measured yet), `decrease`, or `note` (explains why the limit should stay; can only be dismissed).

```sh
tgk suggestions log --limit 20 --json
# {"items": [{"ts_ms", "group", "event": "suggest|accept|dismiss|expire|obsolete",
#             "kind", "from", "to", "rule", "summary", "evidence": {...}}]}
```
