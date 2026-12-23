mod admin;
mod conn;
mod paths;
mod proto;
mod run;
mod server;
mod tui;
mod util;

use clap::{Parser, Subcommand};
use proto::Req;

const RUN_HELP: &str = "\
Run a command under a group's concurrency limit:
  tgk --group <name> [--json] [--wait-timeout <dur>] [--] <command>...

  --json              NDJSON progress events on stderr (default when stderr is not a TTY)
  --wait-timeout <d>  give up waiting after <d> (e.g. 30s, 10m) with exit 124

Exit codes: the command's own code; 124 timeout, 125 tgk error, 126 kicked.

For a skill on how to use tgk, get it with `npx skills add heynemann/tgk-rs`.";

#[derive(Parser)]
#[command(name = "tgk", version, about = "Test gatekeeper: limit concurrent test runs per group", after_help = RUN_HELP)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the queue server with its dashboard, or open a dashboard on the one already running
    Server {
        /// No dashboard; log to stderr. Exits 0 if a server is already running
        #[arg(long)]
        headless: bool,
        /// Start a headless server in the background and return once it is up.
        /// Exits 0 if a server is already running
        #[arg(long)]
        daemon: bool,
    },
    /// Stop the server, wherever it runs. Open dashboards offer to restart it.
    /// Exits 0 if none is running
    Shutdown {
        #[arg(long)]
        json: bool,
    },
    /// Show groups, limits and queued/running entries
    Status {
        #[arg(long, short)]
        group: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read or change server settings and group limits
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
        #[arg(long, global = true)]
        json: bool,
    },
    /// Remove a waiting entry, or stop a running one (SIGTERM, then SIGKILL)
    Kick {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Move a waiting entry to another queue position (1 = next)
    Move {
        id: String,
        #[arg(long)]
        to: usize,
        #[arg(long)]
        json: bool,
    },
    /// List, accept or dismiss concurrency suggestions
    Suggestions {
        #[command(subcommand)]
        cmd: Option<SuggestionCmd>,
        #[arg(long, global = true)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// List every key and value
    List,
    /// Print one value
    Get { key: String },
    /// Set a value, e.g. `group.e2e.max 2`, `group.e2e.max_runtime 30m`,
    /// `server.retention 7d`
    Set {
        key: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
}

#[derive(Subcommand)]
enum SuggestionCmd {
    List,
    Accept {
        id: u64,
    },
    Dismiss {
        id: u64,
    },
    /// Show what the history-based advisor would have suggested (not applied)
    Shadow {
        /// How many recent events to show
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let run_mode = args.first().is_some_and(|a| {
        a.starts_with('-') && !matches!(a.as_str(), "-h" | "--help" | "-V" | "--version")
    });
    let code = if run_mode {
        run::main(&args)
    } else {
        match Cli::parse().cmd {
            Cmd::Server { headless, daemon } => server::main(headless, daemon),
            Cmd::Shutdown { json } => admin::shutdown(json),
            Cmd::Status { group, json } => admin::request(&Req::Status { group }, json),
            Cmd::Config { cmd, json } => admin::request(
                &match cmd {
                    ConfigCmd::List => Req::ConfigList,
                    ConfigCmd::Get { key } => Req::ConfigGet { key },
                    ConfigCmd::Set { key, value } => Req::ConfigSet { key, value },
                },
                json,
            ),
            Cmd::Kick { id, json } => admin::request(&Req::Kick { id }, json),
            Cmd::Move { id, to, json } => admin::request(&Req::Move { id, to }, json),
            Cmd::Suggestions { cmd, json } => admin::request(
                &match cmd {
                    None | Some(SuggestionCmd::List) => Req::Suggestions,
                    Some(SuggestionCmd::Accept { id }) => Req::SuggestionAccept { id },
                    Some(SuggestionCmd::Dismiss { id }) => Req::SuggestionDismiss { id },
                    Some(SuggestionCmd::Shadow { limit }) => Req::ShadowLog { limit },
                },
                json,
            ),
        }
    };
    std::process::exit(code);
}
