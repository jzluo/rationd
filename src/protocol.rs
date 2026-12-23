use crate::config::ResolvedQos;
use crate::sys::HardwareInfo;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead};

/// Upper bound for a single newline-delimited JSON frame on daemon or RPC streams.
pub const MAX_WIRE_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Read one newline-delimited line of raw bytes, capped at `max_bytes`.
/// Returns `Ok(None)` at EOF and `Err(InvalidData)` if the line exceeds `max_bytes`.
pub fn read_bounded_byte_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut raw = Vec::new();
    loop {
        let avail = match reader.fill_buf() {
            Ok([]) => break,
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let (take, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (avail.len(), false),
        };
        if raw.len().saturating_add(take) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("message exceeds maximum size of {max_bytes} bytes"),
            ));
        }
        raw.extend_from_slice(&avail[..take]);
        reader.consume(take);
        if done {
            break;
        }
    }
    Ok((!raw.is_empty()).then_some(raw))
}

/// Read one newline-delimited UTF-8 line, capped at `max_bytes`.
/// Returns `Ok(0)` at EOF and `Err(InvalidData)` if the line exceeds `max_bytes`.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> io::Result<usize> {
    out.clear();
    let Some(raw) = read_bounded_byte_line(reader, max_bytes)? else {
        return Ok(0);
    };
    let n = raw.len();
    *out = String::from_utf8(raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8: {e}")))?;
    Ok(n)
}

pub type JobId = u64;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Mode {
    Shared {
        #[serde(skip_serializing_if = "Option::is_none")]
        cpus: Option<u32>,
    },
    Exclusive {
        #[serde(skip_serializing_if = "Option::is_none")]
        cpus: Option<u32>,
    },
}

impl Mode {
    pub fn is_exclusive(self) -> bool {
        matches!(self, Self::Exclusive { .. })
    }

    pub fn display_short(self, effective_cpus: u32) -> String {
        match self {
            Self::Shared { .. } if effective_cpus > 0 => effective_cpus.to_string(),
            Self::Shared { .. } => "-".to_string(),
            Self::Exclusive { cpus: Some(_) } => format!("excl {effective_cpus}"),
            Self::Exclusive { cpus: None } => "excl".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobOrigin {
    Lease,
    Managed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn terminal_exit_code(self, exit_code: Option<i32>) -> i32 {
        match self {
            Self::Cancelled => 130,
            Self::Failed => exit_code.unwrap_or(1),
            _ => exit_code.unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    Stdout,
    Stderr,
    #[default]
    Both,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSummary {
    pub id: JobId,
    pub mode: Mode,
    pub effective_cpus: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assigned_cpus: Vec<u32>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub mem_mb: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<JobId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after_any: Vec<JobId>,
    pub priority: i32,
    pub origin: JobOrigin,
    pub state: JobState,
    pub label: String,
    pub cwd: String,
    pub cmd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid_start_time: Option<u64>,
    pub submitted_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cancelling: bool,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoadScope {
    #[default]
    Host,
    Container,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostLoad {
    pub cpu_busy: f32,
    pub cpu_total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_cpu_busy: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_cpu_total: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_used_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_mb: Option<u64>,
    #[serde(default)]
    pub scope: LoadScope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub version: String,
    pub daemon_pid: u32,
    pub hostname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    pub allow_submit: bool,
    pub paused: bool,
    pub uptime_secs: u64,
    pub idle_secs: u64,
    pub max_cpus: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_cpus: Option<u32>,
    pub used_cpus: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_mem_mb: Option<u64>,
    pub used_mem_mb: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pool: Option<String>,
    /// Linux cgroup v2 CPU limit status for foreground jobs; omitted off Linux.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_quota: Option<String>,
    /// Linux cgroup v2 CPU limit status for submitted jobs when the daemon is running with
    /// submission enabled and its status differs from `cpu_quota`; omitted otherwise and off Linux.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_cpu_quota: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_locks: Vec<(String, JobId)>,
    pub exclusive_active: Option<JobId>,
    pub shared_qos: ResolvedQos,
    pub hardware: HardwareInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_load: Option<HostLoad>,
    pub running: Vec<JobSummary>,
    pub queued: Vec<JobSummary>,
    pub recent: Vec<JobSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Ping {},
    Status {},
    Pause {
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
    Resume {
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
    SetBudget {
        max_cpus: Option<u32>,
        max_mem_mb: Option<u64>,
        #[serde(default)]
        reset: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
    Clean {
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
    Shutdown {
        #[serde(default)]
        force: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
    Acquire {
        mode: Mode,
        #[serde(default)]
        priority: i32,
        label: String,
        cwd: String,
        cmd: String,
        client_pid: u32,
        #[serde(default)]
        mem_mb: u64,
        #[serde(default)]
        locks: Vec<String>,
        #[serde(default)]
        after: Vec<JobId>,
        #[serde(default)]
        after_any: Vec<JobId>,
        time_limit_secs: Option<u64>,
    },
    RegisterPid {
        child_pid: u32,
    },
    Release {
        exit_code: Option<i32>,
    },
    Submit {
        mode: Mode,
        #[serde(default)]
        priority: i32,
        label: String,
        cwd: String,
        #[serde(default)]
        argv: Vec<String>,
        shell: Option<String>,
        #[serde(default = "default_true")]
        env_caps: bool,
        #[serde(default)]
        mem_mb: u64,
        #[serde(default)]
        locks: Vec<String>,
        #[serde(default)]
        after: Vec<JobId>,
        #[serde(default)]
        after_any: Vec<JobId>,
        time_limit_secs: Option<u64>,
        /// The submitter's full environment; the daemon's own is used when absent.
        #[serde(skip_serializing_if = "Option::is_none")]
        env: Option<BTreeMap<String, String>>,
        /// Variables set on top of the job's environment.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        set_env: BTreeMap<String, String>,
    },
    Wait {
        job_id: JobId,
        timeout_secs: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        waiter: Option<JobId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
    Logs {
        job_id: JobId,
        #[serde(default)]
        stream: LogStream,
        tail_lines: Option<usize>,
        max_bytes: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        offset_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
    Follow {
        job_id: JobId,
        #[serde(default)]
        stream: LogStream,
        tail_lines: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        waiter: Option<JobId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
    Cancel {
        job_id: JobId,
        #[serde(skip_serializing_if = "Option::is_none")]
        admin_token: Option<String>,
    },
}

impl Request {
    /// Attach the local daemon's lease-only admin token to administrative requests when present.
    pub fn attach_admin_token(&mut self, read_token: impl FnOnce() -> Option<String>) {
        match self {
            Self::Pause { admin_token }
            | Self::Resume { admin_token }
            | Self::SetBudget { admin_token, .. }
            | Self::Clean { admin_token }
            | Self::Shutdown { admin_token, .. }
            | Self::Wait { admin_token, .. }
            | Self::Logs { admin_token, .. }
            | Self::Follow { admin_token, .. }
            | Self::Cancel { admin_token, .. }
                if admin_token.is_none() =>
            {
                *admin_token = read_token();
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunOptions {
    pub mode: Mode,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default = "default_true")]
    pub env_caps: bool,
    #[serde(default)]
    pub mem_mb: u64,
    #[serde(default)]
    pub locks: Vec<String>,
    #[serde(default)]
    pub after: Vec<JobId>,
    #[serde(default)]
    pub after_any: Vec<JobId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_limit_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_wait_secs: Option<u64>,
    #[serde(default)]
    pub quiet: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set_env: BTreeMap<String, String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Pong {
        version: String,
        pid: u32,
        allow_submit: bool,
    },
    Status(StatusSnapshot),
    Queued {
        job_id: JobId,
        position: usize,
        waiting_on: Option<String>,
    },
    Granted {
        job_id: JobId,
        effective_cpus: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assigned_cpus: Vec<u32>,
        qos: ResolvedQos,
        #[serde(default, skip_serializing_if = "is_false")]
        explicit_cpu_cap: bool,
    },
    Submitted {
        job_id: JobId,
        state: JobState,
        position: Option<usize>,
    },
    WaitResult {
        finished: bool,
        job: JobSummary,
        stdout_tail: String,
        stderr_tail: String,
    },
    LogsResult {
        job_id: JobId,
        stdout: String,
        stderr: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        stdout_total_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stderr_total_bytes: Option<u64>,
    },
    LogChunk {
        stream: LogStream,
        data: String,
    },
    LogEof {
        job_id: JobId,
        state: JobState,
        exit_code: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cancel_reason: Option<String>,
    },
    Cancelled {
        job_id: JobId,
        reason: String,
    },
    /// Sent by an idle-exiting daemon to backlog connections accepted after socket unlink
    /// so clients retry cleanly onto a fresh daemon without risking duplicate side effects.
    Retry,
    Ok {
        message: String,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::{HostLoad, LoadScope, Request, Response};

    #[test]
    fn requests_keep_their_wire_format_and_reject_unknown_fields() {
        assert_eq!(
            serde_json::to_string(&Request::Status {}).unwrap(),
            r#"{"op":"status"}"#
        );
        for json in [r#"{"op":"status"}"#, r#"{"op":"cancel","job_id":1}"#] {
            serde_json::from_str::<Request>(json).unwrap();
        }
        for json in [
            r#"{"op":"status","future":1}"#,
            r#"{"op":"cancel","job_id":1,"future":1}"#,
        ] {
            assert!(serde_json::from_str::<Request>(json).is_err(), "{json}");
        }
    }

    #[test]
    fn host_load_and_optional_response_fields_round_trip() {
        // Forward compatibility: unknown future fields in Response are ignored.
        let future_granted =
            r#"{"type":"granted","job_id":8,"effective_cpus":2,"qos":"none","future_field":true}"#;
        assert!(serde_json::from_str::<Response>(future_granted).is_ok());

        // HostLoad defaults `scope` to Host and omits `None` optional fields.
        let minimal_load: HostLoad =
            serde_json::from_str(r#"{"cpu_busy":3.25,"cpu_total":16}"#).unwrap();
        assert_eq!(minimal_load.scope, LoadScope::Host);
        assert!(minimal_load.pool_cpu_busy.is_none());
        assert!(minimal_load.pool_cpu_total.is_none());
        assert!(minimal_load.mem_used_mb.is_none());
        assert!(minimal_load.mem_total_mb.is_none());
        let minimal_load_val = serde_json::to_value(&minimal_load).unwrap();
        assert!(minimal_load_val.get("pool_cpu_busy").is_none());
        assert!(minimal_load_val.get("pool_cpu_total").is_none());
        assert!(minimal_load_val.get("mem_used_mb").is_none());
        assert!(minimal_load_val.get("mem_total_mb").is_none());
        assert_eq!(minimal_load_val["scope"], "host");

        let full_load = HostLoad {
            cpu_busy: 12.5,
            cpu_total: 64,
            pool_cpu_busy: Some(4.25),
            pool_cpu_total: Some(16),
            mem_used_mb: Some(32768),
            mem_total_mb: Some(131072),
            scope: LoadScope::Container,
        };
        let encoded = serde_json::to_string(&full_load).unwrap();
        let decoded: HostLoad = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, full_load);
        assert!(encoded.contains(r#""scope":"container""#));
    }
}
