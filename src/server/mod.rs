mod advisor;
pub mod daemon;
mod db;
mod pressure;
mod runstats;
mod sampler;
mod state;

use std::{
    io::IsTerminal,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use state::{NewEntry, State, Tx};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
    task::JoinSet,
};

use crate::{
    paths,
    proto::{ConfigItem, PROTO, Req, Resp},
    tui::{self, Exit, Mode},
    util::now_ms,
};

pub type Shared = Arc<Mutex<State>>;

/// How long a shutdown waits for dashboards and CLIs to be told.
const SHUTDOWN_FLUSH: Duration = Duration::from_secs(1);

pub fn main(headless: bool, daemon: bool) -> i32 {
    let headless =
        daemon || headless || !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal();
    let result = match (server_running(), headless) {
        (true, true) => {
            println!(
                "tgk: server already running on {}",
                paths::socket_path().display()
            );
            Ok(())
        }
        (true, false) => return leave(tui::run(Mode::Attached)),
        (false, _) if daemon => daemon::start().map(|message| {
            println!("tgk: {message}");
            println!("Open its dashboard with `tgk server`; stop it with `tgk shutdown`.");
        }),
        (false, _) => run(headless),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("tgk server: {e}");
            125
        }
    }
}

pub fn server_running() -> bool {
    std::os::unix::net::UnixStream::connect(paths::socket_path()).is_ok()
}

/// Ends the process after a dashboard closed; the terminal is already restored.
fn leave(exit: std::io::Result<Exit>) -> i32 {
    match exit {
        Ok(Exit::Quit { serving }) => {
            if serving {
                let _ = std::fs::remove_file(paths::socket_path());
            }
            0
        }
        Ok(Exit::Stopped { goodbye }) => {
            println!("{goodbye}");
            0
        }
        Ok(Exit::Restart) => {
            let e = Command::new(daemon::program()).arg("server").exec();
            eprintln!("tgk server: cannot restart: {e}");
            125
        }
        Err(e) => {
            eprintln!("tgk server: {e}");
            125
        }
    }
}

fn run(headless: bool) -> anyhow::Result<()> {
    let sock = paths::socket_path();
    let db_path = paths::db_path();
    for dir in [sock.parent(), db_path.parent()].into_iter().flatten() {
        paths::ensure_private_dir(dir)?;
    }
    if server_running() {
        anyhow::bail!(
            "a server is already listening on {}; run `tgk server` in a terminal to open its dashboard",
            sock.display()
        );
    }
    let _ = std::fs::remove_file(&sock);

    let db = db::Db::open(&db_path)
        .map_err(|e| anyhow::anyhow!("opening {}: {e}", db_path.display()))?;
    let st: Shared = Arc::new(Mutex::new(State::load(db, headless)));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (dashboard, shut_down) = rt.block_on(async move {
        let listener = UnixListener::bind(&sock)?;
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
        let dashboard = if headless {
            eprintln!(
                "tgk: listening on {} (db {})",
                sock.display(),
                db_path.display()
            );
            None
        } else {
            Some(std::thread::spawn(|| {
                std::process::exit(leave(tui::run(Mode::Owner)));
            }))
        };
        tokio::spawn(housekeeping(st.clone()));
        tokio::spawn(sampling(st.clone()));
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut stop = st.lock().unwrap().stop.subscribe();
        let mut conns = JoinSet::new();
        let shut_down = loop {
            tokio::select! {
                 accepted = listener.accept() => match accepted {
                      Ok((stream, _)) => {
                          conns.spawn(handle(stream, st.clone(), stop.clone()));
                      }
                      Err(e) => st.lock().unwrap().log(&format!("accept failed: {e}")),
                 },
                 Some(_) = conns.join_next() => {}
                 _ = stop.changed() => break true,
                 _ = tokio::signal::ctrl_c() => break false,
                 _ = term.recv() => break false,
            }
        };
        drop(listener);
        let _ = std::fs::remove_file(&sock);
        if shut_down {
            let told = async { while conns.join_next().await.is_some() {} };
            let _ = tokio::time::timeout(SHUTDOWN_FLUSH, told).await;
        }
        anyhow::Ok((dashboard, shut_down))
    })?;
    // Stops every task and closes the database before a dashboard may restart the server.
    drop(rt);
    match dashboard {
        // It asks whether to restart, and ends the process.
        Some(thread) if shut_down => {
            let _ = thread.join();
        }
        Some(_) => ratatui::restore(),
        None => {}
    }
    Ok(())
}

async fn housekeeping(st: Shared) {
    let mut every = tokio::time::interval(Duration::from_secs(1));
    let mut n: u64 = 0;
    loop {
        every.tick().await;
        n += 1;
        let now = now_ms();
        let mut s = st.lock().unwrap();
        s.tick(now);
        if n.is_multiple_of(30) {
            s.refresh_hist(now);
            s.advisor_tick(now);
        }
        if n.is_multiple_of(3600) {
            s.prune(now);
        }
    }
}

async fn sampling(st: Shared) {
    let Some(mut sampler) = sampler::Sampler::new() else {
        st.lock()
            .unwrap()
            .log("resource sampling unavailable on this system");
        return;
    };
    let mut every = tokio::time::interval(Duration::from_secs(2));
    loop {
        every.tick().await;
        sampler.sample(&st);
    }
}

struct Peer {
    pid: u32,
    cwd: String,
    cmdline: String,
}

impl Peer {
    fn actor(&self) -> String {
        format!("pid {} `{}` in {}", self.pid, self.cmdline, self.cwd)
    }
}

async fn handle(stream: UnixStream, st: Shared, mut stop: watch::Receiver<String>) {
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    let (tx, mut rx) = mpsc::unbounded_channel::<Resp>();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            let mut line = serde_json::to_string(&m).expect("serializable");
            line.push('\n');
            let last = matches!(m, Resp::ShuttingDown { .. });
            if w.write_all(line.as_bytes()).await.is_err() || last {
                break;
            }
        }
    });
    let conn = st.lock().unwrap().next_conn();
    let mut peer: Option<Peer> = None;
    let mut entry: Option<String> = None;
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line,
            _ = stop.changed() => {
                let by = stop.borrow().clone();
                let _ = tx.send(Resp::ShuttingDown { by });
                let _ = writer.await;
                // Not a disconnect: the entry stays in the database for its CLI to
                // reclaim from the next server.
                return;
            }
        };
        let Ok(Some(line)) = line else { break };
        let req: Req = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(Resp::Error {
                    message: format!("bad request: {e}"),
                });
                continue;
            }
        };
        let reply = match (req, &peer) {
            (
                Req::Hello {
                    proto,
                    pid,
                    cwd,
                    cmdline,
                },
                None,
            ) => {
                if proto == PROTO {
                    peer = Some(Peer { pid, cwd, cmdline });
                    let retry = st.lock().unwrap().setting("cli.retry_window");
                    Some(Resp::Welcome {
                        proto: PROTO,
                        retry_window_ms: retry,
                        pid: Some(std::process::id()),
                    })
                } else {
                    Some(Resp::Error {
                        message: format!(
                            "protocol {proto} unsupported (server speaks {PROTO}); upgrade tgk"
                        ),
                    })
                }
            }
            (_, None) => Some(Resp::Error {
                message: "expected hello first".into(),
            }),
            (req, Some(p)) => dispatch(req, p, conn, &tx, &mut entry, &st),
        };
        if let Some(r) = reply {
            let _ = tx.send(r);
        }
    }
    if let Some(id) = entry {
        st.lock().unwrap().disconnect(conn, &id);
    }
    drop(tx);
    let _ = writer.await;
}

fn dispatch(
    req: Req,
    p: &Peer,
    conn: u64,
    tx: &Tx,
    entry: &mut Option<String>,
    st: &Shared,
) -> Option<Resp> {
    let mut s = st.lock().unwrap();
    let err = |message: String| Some(Resp::Error { message });
    match req {
        Req::Hello { .. } => err("duplicate hello".into()),
        Req::Enqueue { .. } | Req::Reattach { .. } if entry.is_some() => {
            err("connection already owns an entry".into())
        }
        Req::Enqueue {
            key,
            group,
            command,
            cwd,
        } => {
            let new = NewEntry {
                id: key.clone(),
                group,
                command,
                cwd,
                cli_pid: p.pid,
                running: false,
                child_pid: None,
                enqueued_ms: now_ms(),
                started_ms: None,
            };
            claim(s.enqueue(conn, tx.clone(), new), entry, key)
        }
        Req::Reattach {
            key,
            group,
            command,
            cwd,
            running,
            child_pid,
            enqueued_ms,
            started_ms,
        } => {
            let new = NewEntry {
                id: key.clone(),
                group,
                command,
                cwd,
                cli_pid: p.pid,
                running,
                child_pid,
                enqueued_ms,
                started_ms,
            };
            claim(s.reattach(conn, tx.clone(), new), entry, key)
        }
        Req::Started { child_pid } => {
            if let Some(id) = entry {
                s.started(id, child_pid);
            }
            None
        }
        Req::Exited { code, cpu_ms } => {
            if let Some(id) = entry.take() {
                s.exited(&id, code, cpu_ms);
            }
            None
        }
        Req::WaitTimeout => {
            if let Some(id) = entry.take() {
                s.wait_timeout(&id);
            }
            None
        }
        Req::Status { group } => Some(Resp::Status {
            groups: s.status(group.as_deref()),
        }),
        Req::ConfigList => Some(Resp::Config {
            items: s.config_items(),
        }),
        Req::ConfigGet { key } => match s.config_get(&key) {
            Ok(value) => Some(Resp::Config {
                items: vec![ConfigItem { key, value }],
            }),
            Err(e) => err(e),
        },
        Req::ConfigSet { key, value } => match s.config_set(&p.actor(), &key, &value) {
            Ok((old, new)) => Some(Resp::ConfigChanged { key, old, new }),
            Err(e) => err(e),
        },
        Req::Kick { id } => Some(done(s.kick(&p.actor(), &id))),
        Req::Move { id, to } => Some(done(s.move_entry(&p.actor(), &id, to))),
        Req::Dashboard => Some(Resp::Dashboard(Box::new(s.dashboard()))),
        Req::Suggestions => Some(Resp::Suggestions {
            items: s.suggestions(),
        }),
        Req::SuggestionAccept { id } => match s.accept_suggestion(&p.actor(), id) {
            Ok((key, old, new)) => Some(Resp::ConfigChanged { key, old, new }),
            Err(e) => err(e),
        },
        Req::SuggestionDismiss { id } => Some(done(s.dismiss_suggestion(id, now_ms()))),
        Req::SuggestionLog { limit } => match s.suggestion_log(limit) {
            Ok(items) => Some(Resp::SuggestionLog { items }),
            Err(e) => err(e),
        },
        Req::Shutdown => Some(done(Ok(s.shutdown(&p.actor())))),
    }
}

fn claim(result: Result<(), String>, entry: &mut Option<String>, key: String) -> Option<Resp> {
    match result {
        Ok(()) => {
            *entry = Some(key);
            None
        }
        Err(message) => Some(Resp::Error { message }),
    }
}

fn done(result: Result<String, String>) -> Resp {
    result.map_or_else(
        |message| Resp::Error { message },
        |message| Resp::Done { message },
    )
}
