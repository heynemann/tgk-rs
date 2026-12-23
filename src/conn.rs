use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
};

use crate::{
    paths,
    proto::{PROTO, Req, Resp},
    util::shell_join,
};

pub struct Conn {
    pub writer: UnixStream,
    pub reader: BufReader<UnixStream>,
    pub retry_window_ms: u64,
    pub server_pid: Option<u32>,
}

pub fn cwd() -> String {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

impl Conn {
    pub fn open() -> io::Result<Conn> {
        let writer = UnixStream::connect(paths::socket_path())?;
        let mut c = Conn {
            reader: BufReader::new(writer.try_clone()?),
            writer,
            retry_window_ms: 0,
            server_pid: None,
        };
        let cmdline = shell_join(&std::env::args().collect::<Vec<_>>());
        c.send(&Req::Hello {
            proto: PROTO,
            pid: std::process::id(),
            cwd: cwd(),
            cmdline,
        })?;
        match c.recv()? {
            Some(Resp::Welcome {
                retry_window_ms,
                pid,
                ..
            }) => {
                c.retry_window_ms = retry_window_ms;
                c.server_pid = pid;
            }
            Some(Resp::Error { message }) => return Err(io::Error::other(message)),
            other => {
                return Err(io::Error::other(format!(
                    "unexpected handshake reply: {other:?}"
                )));
            }
        }
        Ok(c)
    }

    pub fn send(&mut self, req: &Req) -> io::Result<()> {
        let mut line = serde_json::to_vec(req)?;
        line.push(b'\n');
        self.writer.write_all(&line)
    }
    pub fn recv(&mut self) -> io::Result<Option<Resp>> {
        read_resp(&mut self.reader)
    }
}

pub fn read_resp(r: &mut impl BufRead) -> io::Result<Option<Resp>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(io::Error::other)
}

pub fn no_server_message(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            format!(
                "no tgk server running at {}; start one with `tgk server`",
                paths::socket_path().display()
            )
        }
        _ => format!("cannot talk to tgk server: {e}"),
    }
}
