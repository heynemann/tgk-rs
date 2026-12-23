//! Starting the server in the background, outliving the terminal it was started from.
//!
//! It runs inside tmux or screen when one is installed, else in a session of its own.
//! tmux gets a private socket: the user's own tmux server would pass the daemon its old
//! environment (and with it another `TGK_HOME`), and would take it down on
//! `tmux kill-server`.

use std::{
    ffi::OsString,
    fs::File,
    io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use super::server_running;
use crate::{conn::Conn, paths};

const START_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
/// screen returns before its session is listed.
const SESSION_GRACE: Duration = Duration::from_millis(500);
const SESSION: &str = "tgk";
const NOTE: &str = "tgk server is running here in the background.\n\n  \
                    Dashboard: tgk server\n  Stop it:   tgk shutdown\n";
/// `$1` note, `$2` log file, then the command; the note is what attaching shows.
const SCRIPT: &str = r#"printf '%s\n' "$1"; log=$2; shift 2; exec "$@" 2>"$log""#;

/// How this process was invoked, so that after an upgrade a restart runs the new version
/// (the running executable's own path may be gone by then).
pub fn program() -> OsString {
    std::env::args_os()
        .next()
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| SESSION.into())
}

enum Host {
    Tmux(PathBuf),
    Screen,
    /// A plain detached process.
    Own(Child),
}

impl Host {
    fn name(&self) -> &'static str {
        match self {
            Host::Tmux(_) => ", in tmux",
            Host::Screen => ", in screen",
            Host::Own(_) => "",
        }
    }

    /// Why the server can't come up any more, if it can't.
    fn died(&mut self) -> io::Result<Option<String>> {
        let ended = || Ok(Some("its session ended".to_string()));
        match self {
            Host::Tmux(socket) => {
                let mut c = tmux(socket);
                c.args(["has-session", "-t", SESSION]);
                if succeeds(c) { Ok(None) } else { ended() }
            }
            Host::Screen => {
                let list = Command::new("screen").arg("-ls").output()?;
                let list = String::from_utf8_lossy(&list.stdout).into_owned();
                if list.contains(&format!(".{SESSION}\t")) {
                    Ok(None)
                } else {
                    ended()
                }
            }
            Host::Own(child) => Ok(child.try_wait()?.map(|status| status.to_string())),
        }
    }
}

/// Starts a headless server in the background and waits until it answers. Returns what to
/// tell the user.
pub fn start() -> anyhow::Result<String> {
    let dir = paths::state_dir();
    paths::ensure_private_dir(&dir)?;
    let log = dir.join("server.log");
    // A session that can't start, or whose server dies at once, falls through to the
    // plain process, which reports the actual error.
    for launch in [in_tmux, in_screen] {
        // Another dashboard may have restarted it first; don't truncate that one's log.
        if server_running() {
            return Ok("server already running".into());
        }
        if let Some(mut host) = launch(&dir, &log)
            && wait_until_up(&mut host, &log)?.is_none()
        {
            return Ok(started(&host, &log));
        }
    }
    let mut host = Host::Own(detached(&log)?);
    if let Some(why) = wait_until_up(&mut host, &log)? {
        anyhow::bail!(
            "server exited during startup ({why}); see {}",
            log.display()
        );
    }
    Ok(started(&host, &log))
}

fn started(host: &Host, log: &Path) -> String {
    let pid = Conn::open()
        .ok()
        .and_then(|c| c.server_pid)
        .map_or_else(|| "?".to_string(), |p| p.to_string());
    format!(
        "server started in the background (pid {pid}{}, log {})",
        host.name(),
        log.display()
    )
}

/// `None` once the server answers, or why it never will.
fn wait_until_up(host: &mut Host, log: &Path) -> anyhow::Result<Option<String>> {
    let begin = Instant::now();
    while !server_running() {
        let settled = matches!(host, Host::Own(_)) || begin.elapsed() > SESSION_GRACE;
        if settled && let Some(why) = host.died()? {
            return Ok(Some(why));
        }
        if begin.elapsed() > START_TIMEOUT {
            anyhow::bail!("server did not start within 5s; see {}", log.display());
        }
        std::thread::sleep(POLL);
    }
    Ok(None)
}

fn tmux(socket: &Path) -> Command {
    let mut c = Command::new("tmux");
    c.env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .arg("-S")
        .arg(socket)
        .args(["-f", "/dev/null"]);
    c
}

fn in_tmux(dir: &Path, log: &Path) -> Option<Host> {
    let socket = dir.join("tmux.sock");
    let mut c = tmux(&socket);
    c.args(["new-session", "-d", "-s", SESSION]);
    server_script(&mut c, log);
    succeeds(c).then_some(Host::Tmux(socket))
}

fn in_screen(_dir: &Path, log: &Path) -> Option<Host> {
    let mut c = Command::new("screen");
    c.args(["-dmS", SESSION]);
    server_script(&mut c, log);
    succeeds(c).then_some(Host::Screen)
}

fn server_script(c: &mut Command, log: &Path) {
    c.args(["/bin/sh", "-c", SCRIPT, "sh", NOTE])
        .arg(log)
        .arg(program())
        .args(["server", "--headless"]);
}

fn succeeds(mut c: Command) -> bool {
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn detached(log: &Path) -> io::Result<Child> {
    let log = File::create(log)?;
    let mut cmd = Command::new(program());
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
    cmd.spawn()
}
