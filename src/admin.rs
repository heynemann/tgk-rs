use std::time::{Duration, Instant};

use crate::{
    conn::{Conn, no_server_message},
    proto::{GroupStatus, Req, Resp},
    run::EXIT_TGK,
    server::server_running,
    util::{clip, fmt_bytes, fmt_duration, fmt_elapsed, now_ms, one_line},
};

pub fn request(req: &Req, json: bool) -> i32 {
    let resp = Conn::open().and_then(|mut c| {
        c.send(req)?;
        c.recv()?
            .ok_or_else(|| std::io::Error::other("server closed the connection"))
    });
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return error(&no_server_message(&e), json),
    };
    if let Resp::Error { message } = &resp {
        return error(message, json);
    }
    if json {
        let mut v = serde_json::to_value(&resp).expect("serializable");
        if let Some(m) = v.as_object_mut() {
            m.remove("type");
        }
        println!("{v}");
        return 0;
    }
    match resp {
        Resp::Status { groups } => print_status(&groups),
        Resp::Config { items } if items.len() == 1 && !matches!(req, Req::ConfigList) => {
            println!("{}", items[0].value);
        }
        Resp::Config { items } => {
            let w = items.iter().map(|i| i.key.len()).max().unwrap_or(0);
            for i in items {
                println!("{:w$}  {}", i.key, i.value);
            }
        }
        Resp::ConfigChanged { key, old, new } => println!("{key}: {old} → {new}"),
        Resp::Done { message } => println!("{message}"),
        Resp::Suggestions { items } if items.is_empty() => println!("no suggestions"),
        Resp::Suggestions { items } => {
            for s in items {
                let advice = if s.kind == "note" {
                    format!("keep max {}", s.from)
                } else {
                    format!("max {} → {}", s.from, s.to)
                };
                println!("#{} {}: {advice} ({})", s.id, s.group, s.reason);
            }
        }
        Resp::SuggestionLog { items } if items.is_empty() => println!("no suggestions yet"),
        Resp::SuggestionLog { items } => {
            let now = now_ms();
            for e in items {
                let ago = fmt_elapsed(now.saturating_sub(e.ts_ms));
                println!("{ago:>8} ago  {:<8} {}", e.event, e.summary);
            }
        }
        other => println!("{other:?}"),
    }
    0
}

/// Stops the server and returns once it no longer accepts connections, so a new one can
/// be started right after.
pub fn shutdown(json: bool) -> i32 {
    const TIMEOUT: Duration = Duration::from_secs(5);
    let message = if server_running() {
        let reply = Conn::open().and_then(|mut c| {
            c.send(&Req::Shutdown)?;
            c.recv()
        });
        match reply {
            Ok(Some(Resp::Done { message })) => message,
            Ok(Some(Resp::Error { message })) if message.starts_with("bad request") => {
                return error(
                    "the running server is older than `tgk shutdown`; press q in its dashboard \
                     or run `pkill -f 'tgk server'`",
                    json,
                );
            }
            Ok(Some(Resp::Error { message })) => return error(&message, json),
            Ok(other) => return error(&format!("unexpected reply from server: {other:?}"), json),
            Err(e) => return error(&no_server_message(&e), json),
        }
    } else {
        "no server running".to_string()
    };
    let asked = Instant::now();
    while server_running() {
        if asked.elapsed() > TIMEOUT {
            return error("the server is still accepting connections after 5s", json);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if json {
        println!("{}", serde_json::json!({"message": message}));
    } else {
        println!("tgk: {message}");
    }
    0
}

fn error(msg: &str, json: bool) -> i32 {
    if json {
        println!("{}", serde_json::json!({"error": msg}));
    } else {
        eprintln!("tgk: {msg}");
    }
    EXIT_TGK
}

fn opt(v: Option<u64>, f: fn(u64) -> String) -> String {
    v.map_or("-".into(), f)
}

/// Longest command `tgk status` prints; `--json` has all of it.
const COMMAND_WIDTH: usize = 160;

fn print_status(groups: &[GroupStatus]) {
    if groups.is_empty() {
        println!("no groups yet; run `tgk --group <name> <command>` to create one");
        return;
    }
    println!(
        "{:<20} {:>6} {:>4} {:>5} {:>10} {:>10} {:>8} {:>8} {:>9} {:>8}",
        "GROUP",
        "MAX",
        "RUN",
        "WAIT",
        "LONG-WAIT",
        "LONG-RUN",
        "AVG-CPU",
        "AVG-RSS",
        "P50-RUN",
        "TIMEOUTS"
    );
    for g in groups {
        let max = if g.max == 0 {
            "paused".to_string()
        } else {
            g.max.to_string()
        };
        println!(
            "{:<20} {:>6} {:>4} {:>5} {:>10} {:>10} {:>8} {:>8} {:>9} {:>8}",
            g.name,
            max,
            g.running,
            g.waiting,
            opt(g.longest_wait_ms, fmt_elapsed),
            opt(g.longest_run_ms, fmt_elapsed),
            g.avg_cpu.map_or("-".into(), |c| format!("{c:.0}%")),
            opt(g.avg_rss, fmt_bytes),
            opt(g.p50_run_ms, fmt_elapsed),
            g.timeouts,
        );
        if let Some(rt) = g.max_runtime_ms {
            println!("  max runtime {}", fmt_duration(rt));
        }
        if g.pinned {
            println!("  pinned: tgk won't suggest changing its max");
        }
        for e in &g.entries {
            let state = match (e.running, e.position) {
                (true, _) => format!("running {}", opt(e.run_ms, fmt_elapsed)),
                (false, Some(p)) => format!("#{p} waiting {}", fmt_elapsed(e.waited_ms)),
                (false, None) => "waiting".into(),
            };
            let orphan = if e.disconnected {
                " [disconnected]"
            } else {
                ""
            };
            println!(
                "  {}  {state:<18} pid {:<7} {}  ({}){orphan}",
                e.id,
                e.cli_pid,
                clip(&one_line(&e.command), COMMAND_WIDTH),
                e.cwd
            );
        }
    }
}
