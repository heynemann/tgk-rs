use std::{
    io::{self, BufReader, IsTerminal, Write},
    ops::ControlFlow,
    os::unix::{net::UnixStream, process::CommandExt},
    process::Command,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    conn::{Conn, cwd, no_server_message, read_resp},
    proto::{KickReason, Req, Resp},
    util::{fmt_elapsed, millis, now_ms, parse_duration, shell_join},
};

pub const EXIT_TIMEOUT: i32 = 124;
pub const EXIT_TGK: i32 = 125;
pub const EXIT_KICKED: i32 = 126;
const EXIT_NOT_FOUND: i32 = 127;

const POLL: Duration = Duration::from_millis(100);
const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const HUMAN_TICK: Duration = Duration::from_secs(1);
const AGENT_TICK: Duration = Duration::from_secs(5);

type Step = ControlFlow<i32>;

struct Opts {
    group: String,
    json: bool,
    wait_timeout: Option<u64>,
    command: Vec<String>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let (mut group, mut json, mut wait_timeout) = (None, false, None);
    let mut rest = args.iter();
    let mut command = Vec::new();
    while let Some(a) = rest.next() {
        let mut value = |flag: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match a.as_str() {
            "--" => break,
            "-g" | "--group" => group = Some(value(a)?),
            "--json" => json = true,
            "--wait-timeout" => wait_timeout = Some(parse_duration(&value(a)?)?),
            _ => {
                if let Some(g) = a.strip_prefix("--group=") {
                    group = Some(g.to_string());
                } else if let Some(d) = a.strip_prefix("--wait-timeout=") {
                    wait_timeout = Some(parse_duration(d)?);
                } else if a.starts_with('-') {
                    return Err(format!(
                        "unknown option `{a}`; put the command after `--` if it starts with `-`"
                    ));
                } else {
                    command.push(a.clone());
                    break;
                }
            }
        }
    }
    command.extend(rest.cloned());
    let group = group.ok_or("missing --group <name>")?;
    if command.is_empty() {
        return Err("missing command, e.g. `tgk --group e2e make e2e`".into());
    }
    Ok(Opts {
        group,
        json,
        wait_timeout,
        command,
    })
}

struct Out {
    json: bool,
    id: String,
    group: String,
    status_line_shown: bool,
}

impl Out {
    fn event(&self, event: &str, fields: Value) {
        if !self.json {
            return;
        }
        let mut m = json!({"event": event, "id": self.id, "group": self.group, "ts": now_ms()});
        if let (Value::Object(m), Value::Object(f)) = (&mut m, fields) {
            m.extend(f);
        }
        eprintln!("{m}");
    }

    fn status(&mut self, text: &str) {
        if !self.json {
            eprint!("\r\x1b[2K{text}");
            let _ = io::stderr().flush();
            self.status_line_shown = true;
        }
    }

    fn say(&mut self, text: &str) {
        if !self.json {
            self.clear();
            eprintln!("{text}");
        }
    }

    fn fail(&mut self, msg: &str) {
        self.clear();
        self.event("error", json!({"message": msg}));
        if !self.json {
            eprintln!("tgk: {msg}");
        }
    }

    fn clear(&mut self) {
        if self.status_line_shown {
            eprint!("\r\x1b[2K");
            self.status_line_shown = false;
        }
    }
}

enum Ev {
    Msg(u64, Resp),
    Eof(u64),
    Sig(i32),
}

fn spawn_reader(generation: u64, mut reader: BufReader<UnixStream>, tx: Sender<Ev>) {
    std::thread::spawn(move || {
        while let Ok(Some(m)) = read_resp(&mut reader) {
            if tx.send(Ev::Msg(generation, m)).is_err() {
                return;
            }
        }
        let _ = tx.send(Ev::Eof(generation));
    });
}

fn forward_signals(tx: Sender<Ev>) -> io::Result<()> {
    let mut signals =
        signal_hook::iterator::Signals::new([libc::SIGINT, libc::SIGTERM, libc::SIGHUP])?;
    std::thread::spawn(move || {
        for s in signals.forever() {
            let _ = tx.send(Ev::Sig(s));
        }
    });
    Ok(())
}

struct Pos {
    position: usize,
    running: usize,
    max: u32,
    eta_ms: Option<u64>,
    at: Instant,
}

impl Pos {
    fn eta_now(&self) -> Option<u64> {
        self.eta_ms
            .map(|e| e.saturating_sub(millis(self.at.elapsed())))
    }
}

struct Child {
    pgroup: libc::pid_t,
    pid: u32,
    started: Instant,
    started_ms: u64,
    kicked: Option<KickReason>,
    sigkill_at: Option<Instant>,
}

struct Reconnect {
    since: Instant,
    next_try: Instant,
    backoff: Duration,
}

enum Wait {
    Running,
    Stopped,
    /// Exit code and the CPU time of the child plus the descendants it reaped.
    Exited(i32, Option<u64>),
}

fn poll_child(pid: libc::pid_t) -> Wait {
    let mut status = 0;
    // SAFETY: all-zero bytes are a valid `rusage` (plain integers and timevals).
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `status` and `usage` are valid, writable and correctly typed.
    let r = unsafe {
        libc::wait4(
            pid,
            &raw mut status,
            libc::WNOHANG | libc::WUNTRACED,
            &raw mut usage,
        )
    };
    let cpu_ms = || Some(timeval_ms(usage.ru_utime)? + timeval_ms(usage.ru_stime)?);
    match r {
        0 => Wait::Running,
        r if r < 0 => Wait::Exited(EXIT_TGK, None),
        _ if libc::WIFEXITED(status) => Wait::Exited(libc::WEXITSTATUS(status), cpu_ms()),
        _ if libc::WIFSIGNALED(status) => Wait::Exited(128 + libc::WTERMSIG(status), cpu_ms()),
        _ if libc::WIFSTOPPED(status) => Wait::Stopped,
        _ => Wait::Running,
    }
}

fn timeval_ms(t: libc::timeval) -> Option<u64> {
    let secs = u64::try_from(t.tv_sec).ok()?;
    let micros = u64::try_from(t.tv_usec).ok()?;
    Some(secs * 1000 + micros / 1000)
}

fn own_pgrp() -> libc::pid_t {
    // SAFETY: no arguments, cannot fail.
    unsafe { libc::getpgrp() }
}

fn in_foreground_of_tty() -> bool {
    // SAFETY: plain syscalls on fd 0 without pointers.
    unsafe { libc::isatty(0) == 1 && libc::tcgetpgrp(0) == own_pgrp() }
}

fn give_tty(pgroup: libc::pid_t) {
    // SAFETY: no pointer arguments; failure without a tty is harmless.
    unsafe { libc::tcsetpgrp(0, pgroup) };
}

fn signal_group(pgroup: libc::pid_t, sig: i32) {
    // SAFETY: no pointer arguments; a vanished group returns ESRCH.
    unsafe { libc::kill(-pgroup, sig) };
}

fn suspend_self() {
    // SAFETY: raising a signal on ourselves has no memory effects.
    unsafe { libc::raise(libc::SIGSTOP) };
}

fn ignore_background_tty_writes() {
    // SAFETY: installs SIG_IGN, no handler code runs.
    unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
}

fn spawn_in_own_group(cmd: &[String], take_tty: bool) -> io::Result<(libc::pid_t, u32)> {
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]);
    // SAFETY: the hook only calls async-signal-safe functions and does not allocate.
    unsafe {
        c.pre_exec(move || {
            libc::setpgid(0, 0);
            if take_tty {
                libc::tcsetpgrp(0, libc::getpid());
            }
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
            Ok(())
        });
    }
    let pid = c.spawn()?.id();
    let pgroup = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
    // SAFETY: no pointer arguments; EACCES once the child has exec'd is harmless.
    unsafe { libc::setpgid(pgroup, pgroup) };
    if take_tty {
        give_tty(pgroup);
    }
    Ok((pgroup, pid))
}

struct Runner {
    opts: Opts,
    out: Out,
    id: String,
    command: String,
    cwd: String,
    enqueued: Instant,
    enqueued_ms: u64,
    retry_window: Duration,
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    generation: u64,
    writer: Option<UnixStream>,
    pos: Option<Pos>,
    child: Option<Child>,
    tty: bool,
    reconnect: Option<Reconnect>,
    untracked: bool,
    last_tick: Instant,
}

pub fn main(args: &[String]) -> i32 {
    let opts = match parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("tgk: {e}");
            return EXIT_TGK;
        }
    };
    let id = ulid::Ulid::generate().to_string();
    let mut out = Out {
        json: opts.json || !io::stderr().is_terminal(),
        id: id.clone(),
        group: opts.group.clone(),
        status_line_shown: false,
    };
    let conn = match Conn::open() {
        Ok(c) => c,
        Err(e) => {
            out.fail(&no_server_message(&e));
            return EXIT_TGK;
        }
    };
    let (tx, rx) = mpsc::channel();
    if let Err(e) = forward_signals(tx.clone()) {
        out.fail(&format!("cannot install signal handlers: {e}"));
        return EXIT_TGK;
    }
    ignore_background_tty_writes();
    spawn_reader(0, conn.reader, tx.clone());
    let mut runner = Runner {
        command: shell_join(&opts.command),
        opts,
        out,
        id,
        cwd: cwd(),
        enqueued: Instant::now(),
        enqueued_ms: now_ms(),
        retry_window: Duration::from_millis(conn.retry_window_ms),
        tx,
        rx,
        generation: 0,
        writer: Some(conn.writer),
        pos: None,
        child: None,
        tty: false,
        reconnect: None,
        untracked: false,
        last_tick: Instant::now(),
    };
    runner.run()
}

impl Runner {
    fn run(&mut self) -> i32 {
        self.send(&Req::Enqueue {
            key: self.id.clone(),
            group: self.opts.group.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
        });
        let steps: [fn(&mut Self) -> Step; 4] = [
            Self::poll_child,
            Self::handle_next_event,
            Self::try_reconnect,
            Self::while_waiting,
        ];
        loop {
            for step in steps {
                if let ControlFlow::Break(code) = step(self) {
                    return code;
                }
            }
        }
    }

    fn send(&mut self, req: &Req) {
        let Some(w) = &mut self.writer else { return };
        let mut line = serde_json::to_vec(req).expect("requests serialize");
        line.push(b'\n');
        if w.write_all(&line).is_err() {
            self.writer = None;
        }
    }

    fn waited_ms(&self) -> u64 {
        millis(self.enqueued.elapsed())
    }

    fn render_waiting(&mut self) {
        let waited = fmt_elapsed(self.waited_ms());
        let group = &self.opts.group;
        let text = match &self.pos {
            Some(p) => {
                let eta = p
                    .eta_now()
                    .map(|e| format!(" · eta ~{}", fmt_elapsed(e)))
                    .unwrap_or_default();
                let paused = if p.max == 0 { " · group paused" } else { "" };
                format!(
                    "tgk: {group} · #{} in queue · {}/{} running{paused} · waited {waited}{eta}",
                    p.position, p.running, p.max
                )
            }
            None => format!("tgk: {group} · queued · waited {waited}"),
        };
        self.out.status(&text);
    }

    fn poll_child(&mut self) -> Step {
        let Some(c) = &mut self.child else {
            return Step::Continue(());
        };
        match poll_child(c.pgroup) {
            Wait::Exited(code, cpu_ms) => {
                if self.tty {
                    give_tty(own_pgrp());
                }
                let run_ms = millis(c.started.elapsed());
                let kicked = c.kicked;
                self.send(&Req::Exited { code, cpu_ms });
                self.out
                    .event("exited", json!({"code": code, "run_ms": run_ms}));
                return Step::Break(match kicked {
                    Some(KickReason::Kicked) => EXIT_KICKED,
                    Some(KickReason::RuntimeTimeout) => EXIT_TIMEOUT,
                    None => code,
                });
            }
            Wait::Stopped => {
                if self.tty {
                    give_tty(own_pgrp());
                }
                suspend_self();
                self.tty = in_foreground_of_tty();
                if self.tty {
                    give_tty(c.pgroup);
                }
                signal_group(c.pgroup, libc::SIGCONT);
            }
            Wait::Running => {}
        }
        if c.sigkill_at.is_some_and(|at| Instant::now() >= at) {
            signal_group(c.pgroup, libc::SIGKILL);
            c.sigkill_at = None;
        }
        Step::Continue(())
    }

    fn handle_next_event(&mut self) -> Step {
        match self.rx.recv_timeout(POLL) {
            Ok(Ev::Sig(sig)) => self.on_signal(sig),
            Ok(Ev::Msg(g, m)) if g == self.generation => self.on_message(m),
            Ok(Ev::Eof(g)) if g == self.generation && !self.untracked => {
                self.on_server_lost();
                Step::Continue(())
            }
            Ok(_) | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                Step::Continue(())
            }
        }
    }

    fn on_signal(&mut self, sig: i32) -> Step {
        if let Some(c) = &self.child {
            signal_group(c.pgroup, sig);
            return Step::Continue(());
        }
        self.out.clear();
        self.out.event("cancelled", json!({"signal": sig}));
        Step::Break(128 + sig)
    }

    fn on_message(&mut self, m: Resp) -> Step {
        match m {
            Resp::Position {
                position,
                running,
                max,
                eta_ms,
                ..
            } => {
                let event = if self.pos.is_none() {
                    "queued"
                } else {
                    "position"
                };
                self.pos = Some(Pos {
                    position,
                    running,
                    max,
                    eta_ms,
                    at: Instant::now(),
                });
                let fields = json!({"position": position, "running": running, "max": max,
                                    "waited_ms": self.waited_ms(), "eta_ms": eta_ms});
                self.out.event(event, fields);
                self.render_waiting();
                Step::Continue(())
            }
            Resp::Granted { waited_ms } => self.start(waited_ms),
            Resp::Kick { reason, grace_ms } => self.on_kick(reason, grace_ms),
            Resp::Error { message } => {
                self.out.fail(&message);
                if self.child.is_none() {
                    return Step::Break(EXIT_TGK);
                }
                self.untracked = true;
                self.writer = None;
                Step::Continue(())
            }
            _ => Step::Continue(()),
        }
    }

    fn start(&mut self, waited_ms: u64) -> Step {
        self.out.clear();
        self.tty = in_foreground_of_tty();
        match spawn_in_own_group(&self.opts.command, self.tty) {
            Ok((pgroup, pid)) => {
                self.send(&Req::Started { child_pid: pid });
                self.out
                    .event("started", json!({"waited_ms": waited_ms, "child_pid": pid}));
                if waited_ms >= 1000 {
                    let msg = format!(
                        "tgk: {} · started after {} wait",
                        self.opts.group,
                        fmt_elapsed(waited_ms)
                    );
                    self.out.say(&msg);
                }
                self.child = Some(Child {
                    pgroup,
                    pid,
                    started: Instant::now(),
                    started_ms: now_ms(),
                    kicked: None,
                    sigkill_at: None,
                });
                Step::Continue(())
            }
            Err(e) => {
                self.out
                    .fail(&format!("cannot run `{}`: {e}", self.opts.command[0]));
                self.send(&Req::Exited {
                    code: EXIT_NOT_FOUND,
                    cpu_ms: None,
                });
                Step::Break(EXIT_NOT_FOUND)
            }
        }
    }

    fn on_kick(&mut self, reason: KickReason, grace_ms: u64) -> Step {
        let (name, code) = match reason {
            KickReason::Kicked => ("kicked", EXIT_KICKED),
            KickReason::RuntimeTimeout => ("runtime_timeout", EXIT_TIMEOUT),
        };
        self.out.event(name, json!({"grace_ms": grace_ms}));
        let group = &self.opts.group;
        let Some(c) = &mut self.child else {
            self.out
                .say(&format!("tgk: {group} · removed from queue ({name})"));
            return Step::Break(code);
        };
        self.out
            .say(&format!("tgk: {group} · stopping command ({name})"));
        c.kicked = Some(reason);
        signal_group(c.pgroup, libc::SIGTERM);
        c.sigkill_at = Some(Instant::now() + Duration::from_millis(grace_ms));
        Step::Continue(())
    }

    fn on_server_lost(&mut self) {
        self.writer = None;
        let now = Instant::now();
        self.reconnect = Some(Reconnect {
            since: now,
            next_try: now,
            backoff: FIRST_BACKOFF,
        });
        self.out.event(
            "reconnecting",
            json!({"retry_window_ms": millis(self.retry_window)}),
        );
        if self.child.is_none() {
            let msg = format!("tgk: {} · server gone, reconnecting…", self.opts.group);
            self.out.status(&msg);
        }
    }

    fn try_reconnect(&mut self) -> Step {
        let Some(r) = &mut self.reconnect else {
            return Step::Continue(());
        };
        let now = Instant::now();
        if now < r.next_try {
            return Step::Continue(());
        }
        match Conn::open() {
            Ok(c) => {
                self.generation += 1;
                self.writer = Some(c.writer);
                spawn_reader(self.generation, c.reader, self.tx.clone());
                self.reconnect = None;
                self.send(&Req::Reattach {
                    key: self.id.clone(),
                    group: self.opts.group.clone(),
                    command: self.command.clone(),
                    cwd: self.cwd.clone(),
                    running: self.child.is_some(),
                    child_pid: self.child.as_ref().map(|c| c.pid),
                    enqueued_ms: self.enqueued_ms,
                    started_ms: self.child.as_ref().map(|c| c.started_ms),
                });
                self.out.event("reconnected", json!({}));
            }
            Err(_) if now.duration_since(r.since) >= self.retry_window => {
                self.reconnect = None;
                if self.child.is_none() {
                    self.out
                        .fail("server did not come back within cli.retry_window");
                    return Step::Break(EXIT_TGK);
                }
                self.untracked = true;
                self.out.event(
                    "untracked",
                    json!({"message": "server unavailable; command continues untracked"}),
                );
            }
            Err(_) => {
                r.backoff = (r.backoff * 2).min(MAX_BACKOFF);
                r.next_try = now + r.backoff;
            }
        }
        Step::Continue(())
    }

    fn while_waiting(&mut self) -> Step {
        if self.child.is_some() {
            return Step::Continue(());
        }
        if let Some(limit) = self.opts.wait_timeout
            && self.waited_ms() >= limit
        {
            self.send(&Req::WaitTimeout);
            self.out.clear();
            self.out.event("wait_timeout", json!({"waited_ms": limit}));
            if !self.out.json {
                eprintln!(
                    "tgk: {} · gave up after waiting {}",
                    self.opts.group,
                    fmt_elapsed(limit)
                );
            }
            return Step::Break(EXIT_TIMEOUT);
        }
        let every = if self.out.json {
            AGENT_TICK
        } else {
            HUMAN_TICK
        };
        if self.last_tick.elapsed() >= every && self.reconnect.is_none() {
            self.last_tick = Instant::now();
            if let Some(p) = &self.pos {
                let fields = json!({"position": p.position, "running": p.running, "max": p.max,
                                    "waited_ms": self.waited_ms(), "eta_ms": p.eta_now()});
                self.out.event("waiting", fields);
            }
            self.render_waiting();
        }
        Step::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_flags_then_command() {
        let o = parse(&args("--group e2e --json --wait-timeout 5m make e2e -j4")).unwrap();
        assert_eq!(
            (o.group.as_str(), o.json, o.wait_timeout),
            ("e2e", true, Some(300_000))
        );
        assert_eq!(o.command, args("make e2e -j4"));
    }

    #[test]
    fn double_dash_allows_hyphenated_commands() {
        let o = parse(&args("--group=e2e -- -weird --flag")).unwrap();
        assert_eq!(o.command, args("-weird --flag"));
    }

    #[test]
    fn rejects_missing_group_command_or_unknown_flag() {
        assert!(parse(&args("--group e2e")).is_err());
        assert!(parse(&args("make e2e")).is_err());
        assert!(parse(&args("--group e2e --bogus make")).is_err());
        assert!(parse(&args("--group")).is_err());
    }
}
