use serde::{Deserialize, Serialize};

pub const PROTO: u32 = 1;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Req {
    Hello {
        proto: u32,
        pid: u32,
        cwd: String,
        cmdline: String,
    },
    Enqueue {
        key: String,
        group: String,
        command: String,
        cwd: String,
    },
    Reattach {
        key: String,
        group: String,
        command: String,
        cwd: String,
        running: bool,
        child_pid: Option<u32>,
        enqueued_ms: u64,
        started_ms: Option<u64>,
    },
    Started {
        child_pid: u32,
    },
    Exited {
        code: i32,
        /// CPU time of the child and the descendants it reaped; absent from older CLIs.
        #[serde(default)]
        cpu_ms: Option<u64>,
    },
    WaitTimeout,
    Status {
        group: Option<String>,
    },
    ConfigList,
    ConfigGet {
        key: String,
    },
    ConfigSet {
        key: String,
        value: String,
    },
    Kick {
        id: String,
    },
    Move {
        id: String,
        to: usize,
    },
    Suggestions,
    Dashboard,
    SuggestionAccept {
        id: u64,
    },
    SuggestionDismiss {
        id: u64,
    },
    SuggestionLog {
        limit: usize,
    },
    Shutdown,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KickReason {
    Kicked,
    RuntimeTimeout,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Resp {
    Welcome {
        proto: u32,
        retry_window_ms: u64,
        /// The server's; absent from older servers.
        #[serde(default)]
        pid: Option<u32>,
    },
    /// Sent to every connection before a requested shutdown closes it.
    ShuttingDown {
        by: String,
    },
    Position {
        id: String,
        group: String,
        position: usize,
        running: usize,
        max: u32,
        eta_ms: Option<u64>,
    },
    Granted {
        waited_ms: u64,
    },
    Kick {
        reason: KickReason,
        grace_ms: u64,
    },
    Error {
        message: String,
    },
    Status {
        groups: Vec<GroupStatus>,
    },
    Config {
        items: Vec<ConfigItem>,
    },
    ConfigChanged {
        key: String,
        old: String,
        new: String,
    },
    Done {
        message: String,
    },
    Suggestions {
        items: Vec<Suggestion>,
    },
    SuggestionLog {
        items: Vec<SuggestionEvent>,
    },
    Dashboard(Box<Dashboard>),
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Dashboard {
    pub groups: Vec<GroupStatus>,
    pub load: Vec<LoadSample>,
    pub swap: Option<u64>,
    pub ncpu: usize,
    pub total_mem: u64,
    pub suggestions: Vec<Suggestion>,
    pub audit: Vec<AuditEntry>,
    pub toast: Option<String>,
    pub settings: Vec<ConfigItem>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LoadSample {
    pub ts_ms: u64,
    pub cpu: f64,
    pub mem: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AuditEntry {
    pub ts_ms: u64,
    pub actor: String,
    pub key: String,
    pub old: String,
    pub new: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct GroupStatus {
    pub name: String,
    pub max: u32,
    pub max_runtime_ms: Option<u64>,
    /// Never suggest changing `max`; absent from older servers.
    #[serde(default)]
    pub pinned: bool,
    pub running: usize,
    pub waiting: usize,
    pub longest_wait_ms: Option<u64>,
    pub longest_run_ms: Option<u64>,
    pub avg_cpu: Option<f64>,
    pub avg_rss: Option<u64>,
    pub timeouts: u64,
    pub p50_wait_ms: Option<u64>,
    pub p95_wait_ms: Option<u64>,
    pub p50_run_ms: Option<u64>,
    pub p95_run_ms: Option<u64>,
    pub entries: Vec<EntryStatus>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct EntryStatus {
    pub id: String,
    pub running: bool,
    pub position: Option<usize>,
    pub cli_pid: u32,
    pub child_pid: Option<u32>,
    pub cwd: String,
    pub command: String,
    pub waited_ms: u64,
    pub run_ms: Option<u64>,
    pub disconnected: bool,
    pub cpu: Option<f64>,
    pub rss: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ConfigItem {
    pub key: String,
    pub value: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Suggestion {
    pub id: u64,
    pub group: String,
    /// `increase`, `trial`, `decrease`, or `note` (nothing to accept).
    #[serde(default)]
    pub kind: String,
    pub from: u32,
    pub to: u32,
    pub reason: String,
    pub created_ms: u64,
}

/// Something that happened to a suggestion.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SuggestionEvent {
    pub ts_ms: u64,
    pub group: String,
    /// `suggest`, `accept`, `dismiss`, `expire` or `obsolete`.
    pub event: String,
    /// `increase`, `trial`, `decrease` or `note`.
    pub kind: String,
    pub from: u32,
    pub to: u32,
    pub rule: String,
    pub summary: String,
    pub evidence: serde_json::Value,
}
