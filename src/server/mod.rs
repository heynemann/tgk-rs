mod advisor;
mod db;
mod pressure;
mod runstats;
mod sampler;
mod state;

use std::{
    io::IsTerminal,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use state::{NewEntry, State, Tx};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};

use crate::{
    paths,
    proto::{ConfigItem, PROTO, Req, Resp},
    tui::{self, Mode},
    util::now_ms,
};

pub type Shared = Arc<Mutex<State>>;

const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(5);
const DAEMON_POLL: Duration = Duration::from_millis(50);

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
        (true, false) => tui::run(Mode::Attached).map_err(anyhow::Error::from),
        (false, _) if daemon => start_daemon(),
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

fn server_running() -> bool {
    std::os::unix::net::UnixStream::connect(paths::socket_path()).is_ok()
}

fn start_daemon() -> anyhow::Result<()> {
    let dir = paths::state_dir();
    paths::ensure_private_dir(&dir)?;
    let log_path = dir.join("server.log");
    let log = std::fs::File::create(&log_path)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["server", "--headless"])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and takes no pointers.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + DAEMON_START_TIMEOUT;
    while !server_running() {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "server exited during startup ({status}); see {}",
                log_path.display()
            );
        }
        if Instant::now() > deadline {
            anyhow::bail!("server did not start within 5s; see {}", log_path.display());
        }
        std::thread::sleep(DAEMON_POLL);
    }
    println!(
        "tgk: server started in the background (pid {}, log {})",
        child.id(),
        log_path.display()
    );
    Ok(())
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
    rt.block_on(async move {
        let listener = UnixListener::bind(&sock)?;
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
        if headless {
            eprintln!(
                "tgk: listening on {} (db {})",
                sock.display(),
                db_path.display()
            );
        } else {
            let sock = sock.clone();
            std::thread::spawn(move || {
                let res = tui::run(Mode::Owner);
                let _ = std::fs::remove_file(&sock);
                if let Err(e) = res {
                    eprintln!("tgk server: {e}");
                    std::process::exit(125);
                }
                std::process::exit(0);
            });
        }
        tokio::spawn(housekeeping(st.clone()));
        tokio::spawn(sampling(st.clone()));
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        loop {
            tokio::select! {
                 accepted = listener.accept() => match accepted {
                      Ok((stream, _)) => { tokio::spawn(handle(stream, st.clone())); }
                      Err(e) => st.lock().unwrap().log(&format!("accept failed: {e}")),
                 },
                 _ = tokio::signal::ctrl_c() => break,
                 _ = term.recv() => break,
            }
        }
        let _ = std::fs::remove_file(&sock);
        anyhow::Ok(())
    })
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
            s.evaluate_suggestions(now);
            s.shadow_tick(now);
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

async fn handle(stream: UnixStream, st: Shared) {
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    let (tx, mut rx) = mpsc::unbounded_channel::<Resp>();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            let mut line = serde_json::to_string(&m).expect("serializable");
            line.push('\n');
            if w.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let conn = st.lock().unwrap().next_conn();
    let mut peer: Option<Peer> = None;
    let mut entry: Option<String> = None;
    while let Ok(Some(line)) = lines.next_line().await {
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
            items: s.suggestions.clone(),
        }),
        Req::SuggestionAccept { id } => match s.accept_suggestion(&p.actor(), id) {
            Ok((key, old, new)) => Some(Resp::ConfigChanged { key, old, new }),
            Err(e) => err(e),
        },
        Req::SuggestionDismiss { id } => Some(done(s.dismiss_suggestion(id))),
        Req::ShadowLog { limit } => match s.shadow_log(limit) {
            Ok(items) => Some(Resp::ShadowLog { items }),
            Err(e) => err(e),
        },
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
