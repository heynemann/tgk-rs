use std::{
    path::Path,
    process::{Child, Command, Output, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_tgk");

struct Server {
    home: tempfile::TempDir,
    proc: Option<Child>,
}

impl Server {
    fn start() -> Server {
        let home = tempfile::tempdir().unwrap();
        let mut s = Server { home, proc: None };
        s.restart();
        s
    }

    fn restart(&mut self) {
        let proc = Command::new(BIN)
            .args(["server", "--headless"])
            .env("TGK_HOME", self.home.path())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.proc = Some(proc);
        wait_until(|| {
            std::os::unix::net::UnixStream::connect(self.home.path().join("tgk.sock")).is_ok()
        });
    }

    fn kill(&mut self) {
        if let Some(mut p) = self.proc.take() {
            p.kill().unwrap();
            p.wait().unwrap();
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        tgk(self.home.path(), args)
    }

    fn out(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.cmd(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.out(args).stdout).unwrap()
    }

    fn group(&self, name: &str) -> Value {
        let s = self.json(&["status", "--json", "--group", name]);
        s["groups"][0].clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

fn tgk(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.args(args).env("TGK_HOME", home);
    c
}

fn wait_until(mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for condition"
        );
        sleep(Duration::from_millis(50));
    }
}

fn events(out: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn has(evs: &[Value], name: &str) -> bool {
    evs.iter().any(|e| e["event"] == name)
}

#[test]
fn no_server_is_exit_125() {
    let home = tempfile::tempdir().unwrap();
    let out = tgk(home.path(), &["--group", "g", "--json", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&out.stderr).contains("tgk server"));
}

#[test]
fn second_run_waits_for_slot_and_exit_code_passes_through() {
    let s = Server::start();
    let a = s.spawn(&["--group", "g", "--json", "sleep", "1"]);
    wait_until(|| s.group("g")["running"] == 1);
    let b = s.out(&["--group", "g", "--json", "sh", "-c", "exit 7"]);
    assert_eq!(b.status.code(), Some(7));
    let evs = events(&b);
    let queued = evs
        .iter()
        .find(|e| e["event"] == "queued")
        .expect("queued event");
    assert_eq!(queued["position"], 1);
    assert_eq!(queued["max"], 1);
    let started = evs
        .iter()
        .find(|e| e["event"] == "started")
        .expect("started event");
    assert!(started["waited_ms"].as_u64().unwrap() >= 300, "{started}");
    assert_eq!(a.wait_with_output().unwrap().status.code(), Some(0));
}

#[test]
fn config_set_get_validates_and_audits() {
    let s = Server::start();
    let v = s.json(&["config", "set", "group.e2e.max", "3", "--json"]);
    assert_eq!(
        (v["old"].as_str(), v["new"].as_str()),
        (Some("1"), Some("3"))
    );
    assert_eq!(
        String::from_utf8_lossy(&s.out(&["config", "get", "group.e2e.max"]).stdout).trim(),
        "3"
    );
    let v = s.json(&["config", "set", "server.retention", "7d", "--json"]);
    assert_eq!(v["new"], "7d");
    assert_eq!(
        s.out(&["config", "set", "group.e2e.max", "-1"])
            .status
            .code(),
        Some(125)
    );
    assert_eq!(
        s.out(&["config", "set", "server.kick_grace", "soon"])
            .status
            .code(),
        Some(125)
    );
    assert_eq!(
        s.out(&["config", "set", "nope", "1"]).status.code(),
        Some(125)
    );
    assert_eq!(
        s.out(&["config", "set", "group.Bad.max", "1"])
            .status
            .code(),
        Some(125)
    );
}

#[test]
fn wait_timeout_is_124() {
    let s = Server::start();
    s.out(&["config", "set", "group.g.max", "0"]);
    let out = s.out(&["--group", "g", "--json", "--wait-timeout", "500ms", "true"]);
    assert_eq!(out.status.code(), Some(124));
    assert!(has(&events(&out), "wait_timeout"));
    wait_until(|| s.group("g")["waiting"] == 0);
}

#[test]
fn kick_waiting_and_running_and_move() {
    let s = Server::start();
    let run = s.spawn(&["--group", "g", "--json", "sleep", "30"]);
    wait_until(|| s.group("g")["running"] == 1);
    let w1 = s.spawn(&["--group", "g", "--json", "true"]);
    wait_until(|| s.group("g")["waiting"] == 1);
    let w2 = s.spawn(&["--group", "g", "--json", "true"]);
    wait_until(|| s.group("g")["waiting"] == 2);

    let g = s.group("g");
    let waiting: Vec<&Value> = g["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["running"] == false)
        .collect();
    let last = waiting.iter().find(|e| e["position"] == 2).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(s.out(&["move", &last, "--to", "1"]).status.success());
    let g = s.group("g");
    let first = g["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["position"] == 1)
        .unwrap();
    assert_eq!(first["id"], last.as_str());

    assert!(s.out(&["kick", &last]).status.success());
    assert_eq!(w2.wait_with_output().unwrap().status.code(), Some(126));

    let running = g["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["running"] == true)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let t = Instant::now();
    assert!(s.out(&["kick", &running]).status.success());
    assert_eq!(run.wait_with_output().unwrap().status.code(), Some(126));
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!(w1.wait_with_output().unwrap().status.code(), Some(0));
}

#[test]
fn max_runtime_kills_with_124() {
    let s = Server::start();
    s.out(&["config", "set", "group.g.max_runtime", "1s"]);
    let t = Instant::now();
    let out = s.out(&["--group", "g", "--json", "sleep", "30"]);
    assert_eq!(out.status.code(), Some(124));
    assert!(has(&events(&out), "runtime_timeout"));
    assert!(t.elapsed() < Duration::from_secs(10));
}

#[test]
fn clients_survive_server_restart_and_keep_order() {
    let mut s = Server::start();
    let run = s.spawn(&["--group", "g", "--json", "sleep", "2"]);
    wait_until(|| s.group("g")["running"] == 1);
    let wait = s.spawn(&["--group", "g", "--json", "true"]);
    wait_until(|| s.group("g")["waiting"] == 1);

    s.kill();
    sleep(Duration::from_millis(300));
    s.restart();

    let run = run.wait_with_output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert!(
        has(&events(&run), "reconnected"),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let wait = wait.wait_with_output().unwrap();
    assert_eq!(wait.status.code(), Some(0));
    assert!(has(&events(&wait), "started"));
    wait_until(|| s.group("g")["running"] == 0 && s.group("g")["waiting"] == 0);
}

#[test]
fn daemon_starts_in_background_and_repeat_starts_are_no_ops() {
    let home = tempfile::tempdir().unwrap();
    let started = tgk(home.path(), &["server", "--daemon"]).output().unwrap();
    assert!(started.status.success(), "{started:?}");
    let stdout = String::from_utf8_lossy(&started.stdout).to_string();
    let pid = stdout
        .split("pid ")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .expect("daemon prints its pid")
        .to_string();
    assert!(
        tgk(home.path(), &["status"])
            .output()
            .unwrap()
            .status
            .success()
    );

    for flag in ["--daemon", "--headless"] {
        let again = tgk(home.path(), &["server", flag]).output().unwrap();
        assert!(again.status.success(), "{flag}: {again:?}");
        assert!(String::from_utf8_lossy(&again.stdout).contains("already running"));
    }

    Command::new("kill").arg(&pid).status().unwrap();
    wait_until(|| {
        !tgk(home.path(), &["status"])
            .output()
            .unwrap()
            .status
            .success()
    });
}

fn up(home: &Path) -> bool {
    tgk(home, &["status"]).output().unwrap().status.success()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn shutdown_stops_the_server_and_queued_runs_survive_it() {
    let mut s = Server::start();
    let run = s.spawn(&["--group", "g", "--json", "sleep", "2"]);
    wait_until(|| s.group("g")["running"] == 1);
    let wait = s.spawn(&["--group", "g", "--json", "true"]);
    wait_until(|| s.group("g")["waiting"] == 1);

    let stopped = s.out(&["shutdown"]);
    assert!(stopped.status.success(), "{stopped:?}");
    let message = stdout(&stopped);
    assert!(message.contains("keep going (1)"), "{message}");
    assert!(message.contains("waiting ones (1)"), "{message}");
    assert!(!up(s.home.path()), "stopped before `tgk shutdown` returns");
    assert!(s.proc.take().unwrap().wait().unwrap().success());

    s.restart();
    for client in [run, wait] {
        let out = client.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        assert!(has(&events(&out), "reconnected"), "{out:?}");
    }
    assert_eq!(s.group("g")["waiting"], 0);
}

#[test]
fn shutdown_without_a_server_is_a_no_op() {
    let home = tempfile::tempdir().unwrap();
    let out = tgk(home.path(), &["shutdown"]).output().unwrap();
    assert!(out.status.success());
    assert!(stdout(&out).contains("no server running"));
}

/// Starts and stops a daemon with only `tools` (name, target) on its PATH.
fn daemon_with_tools(tools: &[(&str, &Path)]) -> String {
    let home = tempfile::tempdir().unwrap();
    let path = tempfile::tempdir().unwrap();
    for (name, target) in tools {
        std::os::unix::fs::symlink(target, path.path().join(name)).unwrap();
    }
    let cmd = |args: &[&str]| {
        let mut c = tgk(home.path(), args);
        c.env("PATH", path.path());
        c
    };
    let started = cmd(&["server", "--daemon"]).output().unwrap();
    assert!(started.status.success(), "{started:?}");
    assert!(up(home.path()));
    let stopped = cmd(&["shutdown"]).output().unwrap();
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(!up(home.path()));
    stdout(&started)
}

fn installed(tool: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(tool))
        .find(|p| p.is_file())
}

#[test]
fn daemon_runs_in_tmux_or_screen_when_installed() {
    for tool in ["tmux", "screen"] {
        let Some(path) = installed(tool) else {
            eprintln!("skipped: no {tool}");
            continue;
        };
        let out = daemon_with_tools(&[(tool, &path)]);
        assert!(out.contains(&format!("in {tool}")), "{out}");
    }
}

#[test]
fn daemon_falls_back_to_a_plain_process() {
    let out = daemon_with_tools(&[]);
    assert!(!out.contains("in tmux") && !out.contains("in screen"));
    // Installed but unusable: one fails to start a session, one's session dies at once.
    let broken = [Path::new("/usr/bin/false"), Path::new("/usr/bin/true")];
    let out = daemon_with_tools(&[("tmux", broken[0]), ("screen", broken[1])]);
    assert!(
        !out.contains("in tmux") && !out.contains("in screen"),
        "{out}"
    );
}

#[test]
fn daemon_reports_why_the_server_cannot_start() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("state.db"), "not a database, just text").unwrap();
    let out = tgk(home.path(), &["server", "--daemon"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("server.log"), "{err}");
    let log = std::fs::read_to_string(home.path().join("server.log")).unwrap();
    assert!(log.contains("opening"), "{log}");
}
