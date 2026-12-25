use crate::config::{self, EffectiveConfig};
use crate::protocol::{
    JobId, JobState, LogStream, MAX_WIRE_LINE_BYTES, Mode, Request, Response, RunOptions,
    StatusSnapshot, read_bounded_byte_line, read_bounded_line,
};
use crate::runner::{self, SpawnSpec};
use crate::sys::{self, FileLock, JobTarget};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

enum ConnectErr {
    NotRunning,
    Fatal(String),
}

enum WireError {
    Disconnected(String),
    TimedOut(String),
    Other(String),
}

impl WireError {
    fn into_string(self) -> String {
        match self {
            WireError::Disconnected(s) | WireError::TimedOut(s) | WireError::Other(s) => s,
        }
    }
}

fn verify_socket_parent_owned(socket_path: &Path) -> Result<bool, String> {
    let Some(parent) = socket_path.parent() else {
        return Ok(true);
    };
    if parent.as_os_str().is_empty() || parent == Path::new(".") {
        return Ok(true);
    }
    let meta = match fs::symlink_metadata(parent) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!(
                "failed to stat socket directory {}: {e}",
                parent.display()
            ));
        }
    };
    let me = sys::current_euid();
    if meta.uid() != me {
        return Err(format!(
            "refusing to connect: socket directory {} is owned by uid {} (expected {}); set RATION_STATE_DIR to a directory you own",
            parent.display(),
            meta.uid(),
            me
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "refusing to connect: {} is not a directory",
            parent.display()
        ));
    }
    Ok(true)
}

/// Connect to `socket_path` only after verifying path length, parent-directory ownership,
/// socket file ownership/type (rejecting symlinks), and the live peer daemon's EUID.
fn connect_verified(socket_path: &Path) -> Result<UnixStream, ConnectErr> {
    sys::check_socket_path_len(socket_path).map_err(ConnectErr::Fatal)?;
    match verify_socket_parent_owned(socket_path) {
        Ok(false) => return Err(ConnectErr::NotRunning),
        Ok(true) => {}
        Err(e) => return Err(ConnectErr::Fatal(e)),
    }

    let me = sys::current_euid();
    match fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(ConnectErr::Fatal(format!(
                    "refusing to connect: {} is not a Unix socket",
                    socket_path.display()
                )));
            }
            if meta.uid() != me {
                return Err(ConnectErr::Fatal(format!(
                    "refusing to connect: {} is owned by uid {} (expected {})",
                    socket_path.display(),
                    meta.uid(),
                    me
                )));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(ConnectErr::NotRunning),
        Err(e) => {
            return Err(ConnectErr::Fatal(format!(
                "failed to stat {}: {e}",
                socket_path.display()
            )));
        }
    }

    let stream = match UnixStream::connect(socket_path) {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset
            ) =>
        {
            return Err(ConnectErr::NotRunning);
        }
        Err(e) => {
            return Err(ConnectErr::Fatal(format!(
                "failed to connect to {}: {e}",
                socket_path.display()
            )));
        }
    };

    match sys::peer_uid(&stream) {
        Ok(uid) if uid == me => Ok(stream),
        Ok(uid) => Err(ConnectErr::Fatal(format!(
            "refusing to use daemon at {}: peer uid {} does not match current uid {}",
            socket_path.display(),
            uid,
            me
        ))),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::NotConnected | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
            ) || e.raw_os_error() == Some(libc::ENOTCONN) =>
        {
            Err(ConnectErr::NotRunning)
        }
        Err(e) => Err(ConnectErr::Fatal(format!(
            "failed to verify daemon peer uid at {}: {e}",
            socket_path.display()
        ))),
    }
}

fn connect_or_start(cfg: &EffectiveConfig) -> Result<UnixStream, String> {
    match connect_verified(&cfg.socket_path) {
        Ok(stream) => return Ok(stream),
        Err(ConnectErr::Fatal(e)) => return Err(e),
        Err(ConnectErr::NotRunning) => {}
    }

    if let Some(parent) = cfg.socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let ensure = if cfg.owns_socket_dir {
            sys::ensure_private_dir(parent)
        } else {
            sys::ensure_owned_dir(parent)
        };
        ensure.map_err(|e| {
            let hint = if e.kind() == ErrorKind::PermissionDenied {
                "; set RATION_STATE_DIR to a directory you own"
            } else {
                ""
            };
            format!("invalid socket directory {}: {e}{hint}", parent.display())
        })?;
    }

    let mut startup_lock = Some(
        FileLock::lock_exclusive(&cfg.lock_path)
            .map_err(|e| format!("failed to lock {}: {e}", cfg.lock_path.display()))?,
    );

    match connect_verified(&cfg.socket_path) {
        Ok(stream) => return Ok(stream),
        Err(ConnectErr::Fatal(e)) => return Err(e),
        Err(ConnectErr::NotRunning) => {}
    }

    if let Ok(meta) = fs::symlink_metadata(&cfg.socket_path) {
        let me = sys::current_euid();
        if !meta.file_type().is_socket() || meta.uid() != me {
            return Err(format!(
                "refusing to remove non-owned or non-socket path {}",
                cfg.socket_path.display()
            ));
        }
        let _ = fs::remove_file(&cfg.socket_path);
    }

    let (child, log_offset) = spawn_daemon(cfg)?;
    let mut child = Some(child);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut delay = Duration::from_millis(5);
    loop {
        match connect_verified(&cfg.socket_path) {
            Ok(stream) => {
                if let Some(c) = child {
                    reap_in_background(c);
                }
                return Ok(stream);
            }
            Err(ConnectErr::Fatal(e)) => {
                if let Some(c) = child {
                    reap_in_background(c);
                }
                return Err(e);
            }
            Err(ConnectErr::NotRunning) => {
                if let Some(ref mut c) = child
                    && let Ok(Some(status)) = c.try_wait()
                {
                    child = None;
                    if status.success() {
                        // A duplicate daemon exits 0 when the owning daemon holds the lifetime
                        // lock; release daemon.lock so the owner can restore the socket.
                        drop(startup_lock.take());
                        continue;
                    }
                    let detail = last_log_line(&cfg.daemon_log_path, log_offset)
                        .unwrap_or_else(|| format!("see {}", cfg.daemon_log_path.display()));
                    return Err(format!(
                        "ration daemon failed to start ({status}): {detail}"
                    ));
                }
                if Instant::now() >= deadline {
                    if let Some(c) = child {
                        reap_in_background(c);
                    }
                    let suffix = last_log_line(&cfg.daemon_log_path, log_offset)
                        .map(|line| format!(": {line}"))
                        .unwrap_or_default();
                    return Err(format!(
                        "timed out waiting for ration daemon at {}{suffix}",
                        cfg.socket_path.display()
                    ));
                }
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
            }
        }
    }
}

fn reap_in_background(mut child: Child) {
    // Reap the detached daemon on exit so long-lived callers do not accumulate zombies.
    let _ = thread::Builder::new()
        .name("rationd-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
}

fn last_log_line(path: &Path, start_offset: u64) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    if f.metadata().ok()?.len() <= start_offset {
        return None;
    }
    f.seek(SeekFrom::Start(start_offset)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    String::from_utf8_lossy(&buf)
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn spawn_daemon(cfg: &EffectiveConfig) -> Result<(Child, u64), String> {
    if let Some(parent) = cfg.daemon_log_path.parent()
        && !parent.as_os_str().is_empty()
    {
        sys::ensure_private_dir(parent).map_err(|e| format!("create state dir failed: {e}"))?;
    }

    // Resolve symlinks so invoking through a `cargo` shim always executes `ration`, never `cargo`,
    // while keeping Homebrew's unversioned `opt` link so `brew upgrade` doesn't break running daemons.
    let canon_exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| format!("failed to resolve ration binary path: {e}"))?;
    let exe = sys::stable_exe_path(&canon_exe);

    let log_file = sys::create_private_file(&cfg.daemon_log_path, true)
        .map_err(|e| format!("failed to open {}: {e}", cfg.daemon_log_path.display()))?;
    let log_offset = log_file.metadata().map(|m| m.len()).unwrap_or(0);
    let err_file = log_file
        .try_clone()
        .map_err(|e| format!("clone daemon log handle failed: {e}"))?;

    let daemon_cwd = {
        let home = config::home_dir();
        if home.is_dir() {
            home
        } else {
            std::path::PathBuf::from("/")
        }
    };

    let mut cmd = Command::new(exe);
    cmd.args(["daemon", "--spawned-under-lock"])
        .current_dir(daemon_cwd)
        .env_remove("RATION_HELD")
        .env_remove("RATION_JOB_ID")
        .env_remove("RATION_JOB_SOCKET")
        .env_remove("RATION_BYPASS")
        .env_remove("RATION_SHIM_PID")
        .env_remove("RATION_SHIM_DEPTH")
        .env_remove("RATION_CPU_LIST")
        .env_remove("RATION_MEM_MB")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file));

    // Propagate absolutized explicit path overrides (and relative XDG dirs) so changing cwd to
    // $HOME does not shift them, without injecting RATION_SOCKET when default Linux split paths apply.
    if config::env_non_empty("RATION_SOCKET").is_some() {
        cmd.env("RATION_SOCKET", &cfg.socket_path);
    }
    if config::env_non_empty("RATION_CONFIG").is_some()
        || std::env::var_os("XDG_CONFIG_HOME").is_some_and(|v| Path::new(&v).is_relative())
    {
        cmd.env("RATION_CONFIG", &cfg.config_path);
    }
    if config::env_non_empty("RATION_STATE_DIR").is_some()
        && let Some(state_root) = cfg.lock_path.parent()
        && !state_root.as_os_str().is_empty()
    {
        cmd.env("RATION_STATE_DIR", state_root);
    }
    for var in ["XDG_STATE_HOME", "XDG_CACHE_HOME"] {
        if let Some(val) = config::env_non_empty(var)
            && Path::new(&val).is_relative()
        {
            cmd.env(var, config::absolutize_path(PathBuf::from(val)));
        }
    }

    // Do not inherit tight per-thread caps (e.g. OMP_NUM_THREADS=1) from the triggering client.
    for &var in runner::THREAD_ENV_VARS {
        cmd.env_remove(var);
    }

    sys::configure_detached_daemon(&mut cmd);

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn ration daemon: {e}"))?;
    Ok((child, log_offset))
}

fn read_admin_token(cfg: &EffectiveConfig) -> Option<String> {
    fs::read_to_string(&cfg.admin_token_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn with_admin_token(cfg: &EffectiveConfig, req: &Request) -> Request {
    let mut owned = req.clone();
    owned.attach_admin_token(|| read_admin_token(cfg));
    owned
}

/// Return local daemon status without auto-starting a daemon. When no daemon is running,
/// returns an offline snapshot with `daemon_pid == 0`, live `host_load`, and read-only recent
/// history.
pub fn status_local_no_autostart(
    cfg: &EffectiveConfig,
    timeout: Option<Duration>,
) -> Result<StatusSnapshot, String> {
    if !cfg.config_errors.is_empty() {
        return Err(format!(
            "invalid configuration: {}",
            cfg.config_errors.join("; ")
        ));
    }
    match send_local_if_running_with_timeout(cfg, &Request::Status {}, timeout)? {
        Some(Response::Status(mut snap)) => {
            // Probe foreground limits from this process and submitted limits from the daemon's
            // cgroup using the caller's environment.
            let fg_quota = sys::cpu_quota_status(cfg.cpu_quota, None);
            let submit_quota = if snap.daemon_pid > 0 && snap.allow_submit {
                let daemon_quota = sys::cpu_quota_status(cfg.cpu_quota, Some(snap.daemon_pid));
                (daemon_quota != fg_quota).then_some(daemon_quota).flatten()
            } else {
                None
            };
            snap.cpu_quota = fg_quota;
            snap.submit_cpu_quota = submit_quota;
            Ok(snap)
        }
        Some(Response::Error { message }) => Err(message),
        Some(_) => Err("unexpected response from daemon".to_string()),
        None => {
            let host_load = crate::load::sample_host_load(&cfg.cpu_pool_ids);
            Ok(StatusSnapshot {
                version: env!("CARGO_PKG_VERSION").to_string(),
                daemon_pid: 0,
                hostname: sys::hostname(),
                home: Some(config::home_dir().display().to_string()),
                allow_submit: cfg.allow_submit,
                paused: false,
                uptime_secs: 0,
                idle_secs: cfg.idle_secs,
                max_cpus: cfg.max_cpus,
                default_cpus: cfg.default_cpus,
                used_cpus: 0,
                max_mem_mb: cfg.max_mem_mb,
                used_mem_mb: 0,
                cpu_pool: cfg.cpu_pool_spec.clone(),
                cpu_quota: sys::cpu_quota_status(cfg.cpu_quota, None),
                submit_cpu_quota: None,
                held_locks: Vec::new(),
                exclusive_active: None,
                shared_qos: cfg.shared_qos,
                hardware: cfg.hardware.clone(),
                host_load,
                running: Vec::new(),
                queued: Vec::new(),
                recent: crate::daemon::load_recent_readonly(&cfg.logs_dir),
            })
        }
    }
}

/// Send a request to an already-running local daemon without auto-starting one.
/// Returns `Ok(None)` if no daemon is listening on `cfg.socket_path`.
pub fn send_local_if_running(
    cfg: &EffectiveConfig,
    req: &Request,
) -> Result<Option<Response>, String> {
    send_local_if_running_with_timeout(cfg, req, None)
}

fn send_local_if_running_with_timeout(
    cfg: &EffectiveConfig,
    req: &Request,
    timeout: Option<Duration>,
) -> Result<Option<Response>, String> {
    let mut stream = match connect_verified(&cfg.socket_path) {
        Ok(s) => s,
        Err(ConnectErr::NotRunning) => return Ok(None),
        Err(ConnectErr::Fatal(e)) => return Err(e),
    };
    if let Some(dur) = timeout {
        let _ = stream.set_read_timeout(Some(dur));
        let _ = stream.set_write_timeout(Some(dur));
    }
    let timeout_msg = |fallback: String| match timeout {
        Some(d) => format!("ration daemon did not respond within {}s", d.as_secs()),
        None => fallback,
    };
    let req = with_admin_token(cfg, req);
    match write_request(&mut stream, &req) {
        Ok(()) => {}
        Err(WireError::Disconnected(_)) => return Ok(None),
        Err(WireError::TimedOut(e)) => return Err(timeout_msg(e)),
        Err(WireError::Other(e)) => return Err(e),
    }
    let mut reader = BufReader::new(stream);
    match read_response(&mut reader) {
        Ok(Response::Retry) => Ok(None),
        Ok(resp) => Ok(Some(resp)),
        Err(WireError::Disconnected(_)) => Ok(None),
        Err(WireError::TimedOut(e)) => Err(timeout_msg(e)),
        Err(WireError::Other(e)) => Err(e),
    }
}

pub fn send_local(cfg: &EffectiveConfig, req: &Request) -> Result<Response, String> {
    // Only idempotent requests retry on an ambiguous disconnect. Non-idempotent `Submit` (and
    // `Wait`/`Cancel`/`Shutdown`) never retry on EOF/reset, so a crash after dispatch cannot
    // execute a job twice; an idle-exiting daemon replies `Response::Retry` explicitly instead.
    let retry_on_disconnect = !matches!(
        req,
        Request::Submit { .. }
            | Request::Wait { .. }
            | Request::Cancel { .. }
            | Request::Shutdown { .. }
    );
    for attempt in 0..2 {
        let mut stream = connect_or_start(cfg)?;
        let req_with_token = with_admin_token(cfg, req);
        match write_request(&mut stream, &req_with_token) {
            Ok(()) => {}
            Err(WireError::Disconnected(_)) if attempt == 0 && retry_on_disconnect => continue,
            Err(e) => return Err(e.into_string()),
        }
        let mut reader = BufReader::new(stream);
        match read_response(&mut reader) {
            Ok(Response::Retry) if attempt == 0 => continue,
            Ok(Response::Retry) => {
                return Err("ration daemon exited while handling request".to_string());
            }
            Ok(resp) => return Ok(resp),
            Err(WireError::Disconnected(_)) if attempt == 0 && retry_on_disconnect => continue,
            Err(e) => return Err(e.into_string()),
        }
    }
    Err("failed to communicate with ration daemon".to_string())
}

pub fn is_local_host(host: Option<&str>) -> bool {
    matches!(host, None | Some("local"))
}

fn outer_job_matches_daemon(cfg: &EffectiveConfig) -> bool {
    let Some(origin_sock) = std::env::var_os("RATION_JOB_SOCKET") else {
        return true;
    };
    if origin_sock.is_empty() {
        return true;
    }
    let origin_path = Path::new(&origin_sock);
    origin_path == cfg.socket_path
        || sys::file_id(origin_path)
            .ok()
            .zip(sys::file_id(&cfg.socket_path).ok())
            .is_some_and(|(a, b)| a == b)
}

pub fn current_outer_job_id_for(cfg: &EffectiveConfig) -> Option<JobId> {
    if !config::env_is_truthy("RATION_HELD") || !outer_job_matches_daemon(cfg) {
        return None;
    }
    config::env_non_empty("RATION_JOB_ID").and_then(|s| s.parse::<JobId>().ok())
}

pub fn send_to_host(
    cfg: &EffectiveConfig,
    host: Option<&str>,
    req: &Request,
) -> Result<Response, String> {
    match host {
        h if is_local_host(h) => send_local(cfg, req),
        Some(h) => send_remote_with_timeout(cfg, h, req, None),
        None => unreachable!(),
    }
}

/// Build a POSIX-safe remote shell command that works regardless of whether the remote user's
/// login shell is bash, zsh, fish, tcsh, or nushell, and expands leading `~` on `ration_bin`.
fn build_remote_posix_cmd(
    ration_bin: &str,
    args: &[String],
    remote_host: Option<&str>,
    rpc_start_marker: bool,
) -> String {
    let mut parts = Vec::with_capacity(args.len() + 2);
    if let Some(h) = remote_host {
        parts.push(shell_quote(h));
    }
    parts.push(shell_quote(ration_bin));
    for a in args {
        parts.push(shell_quote(a));
    }
    let host_prefix = if remote_host.is_some() {
        "export RATION_REMOTE_HOST=\"$1\"; shift; "
    } else {
        ""
    };
    let start_prefix = if rpc_start_marker {
        format!("printf \"\\n{RPC_START_MARKER}\\n\"; ")
    } else {
        String::new()
    };
    format!(
        "/bin/sh -c '{host_prefix}PATH=\"$HOME/.local/bin:$HOME/.cargo/bin${{PATH:+:$PATH}}\"; case \"$1\" in \"~\") bin=\"$HOME\";; \"~/\"*) bin=\"$HOME/${{1#\"~/\"}}\";; */*) bin=\"$1\";; *) bin=\"$1\"; if ! command -v \"$bin\" >/dev/null 2>&1; then for d in /opt/homebrew/bin /usr/local/bin; do if [ -x \"$d/$bin\" ] && [ ! -d \"$d/$bin\" ]; then bin=\"$d/$bin\"; break; fi; done; fi;; esac; shift; {start_prefix}exec \"$bin\" \"$@\"' _ {}",
        parts.join(" ")
    )
}

/// Encode a `RunOptions` payload as `<byte_len>\n<json>` so it can be sent over SSH stdin without
/// putting secrets or large scripts on any process command line and without consuming user stdin.
fn encode_remote_run_payload(payload: &RunOptions) -> Result<Vec<u8>, String> {
    let json = serde_json::to_vec(payload)
        .map_err(|e| format!("failed to serialize remote run payload: {e}"))?;
    if json.len() > MAX_WIRE_LINE_BYTES {
        return Err(format!(
            "remote run payload exceeds maximum size of {MAX_WIRE_LINE_BYTES} bytes"
        ));
    }
    let header = format!("{}\n", json.len());
    let mut out = Vec::with_capacity(header.len() + json.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(&json);
    Ok(out)
}

fn read_fd_exact(fd: libc::c_int, buf: &mut [u8]) -> Result<(), String> {
    let mut off = 0;
    while off < buf.len() {
        let rc = unsafe {
            libc::read(
                fd,
                buf[off..].as_mut_ptr().cast::<libc::c_void>(),
                buf.len() - off,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("failed reading remote run payload: {err}"));
        }
        if rc == 0 {
            return Err("unexpected EOF while reading remote run payload".to_string());
        }
        off += rc as usize;
    }
    Ok(())
}

/// Read `<byte_len>\n<json>` directly from fd 0 without buffering past the payload, leaving
/// subsequent user stdin bytes intact for the spawned command.
pub fn read_remote_run_payload_from_stdin() -> Result<RunOptions, String> {
    let fd = libc::STDIN_FILENO;
    let mut header = Vec::with_capacity(16);
    loop {
        let mut b = [0u8; 1];
        read_fd_exact(fd, &mut b)?;
        if b[0] == b'\n' {
            break;
        }
        header.push(b[0]);
        if header.len() > 16 {
            return Err("invalid remote run payload header".to_string());
        }
    }
    let len_str = std::str::from_utf8(&header)
        .map_err(|_| "invalid UTF-8 in remote run payload header".to_string())?
        .trim();
    let len: usize = len_str
        .parse()
        .map_err(|_| format!("invalid remote run payload length '{len_str}'"))?;
    if len == 0 || len > MAX_WIRE_LINE_BYTES {
        return Err(format!("invalid remote run payload size: {len} bytes"));
    }
    let mut body = vec![0u8; len];
    read_fd_exact(fd, &mut body)?;
    serde_json::from_slice(&body).map_err(|e| format!("invalid remote run payload JSON: {e}"))
}

/// Watch stdout for hangup (closed pipe/socket) and run `on_hup` once detected.
fn watch_stdout_hup_with(on_hup: impl FnOnce() + Send + 'static) {
    let _ = thread::Builder::new()
        .name("ration-stdout-watch".to_string())
        .spawn(move || {
            loop {
                let mut pfd = libc::pollfd {
                    fd: libc::STDOUT_FILENO,
                    // Request POLLOUT so macOS XNU also reports POLLHUP when a pipe's read end closes.
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
                if rc > 0 {
                    let err_or_hup = (pfd.revents & (libc::POLLERR | libc::POLLHUP)) != 0;
                    // On macOS XNU, `poll()` returns `POLLNVAL` for character devices like `/dev/null`;
                    // distinguish them from a genuinely closed fd 1 via `fcntl(F_GETFD)`.
                    let closed_fd = (pfd.revents & libc::POLLNVAL) != 0
                        && unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_GETFD) } < 0;
                    if err_or_hup || closed_fd {
                        on_hup();
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
}

/// Watch stdout for hangup (closed SSH pipe/socket) and send SIGTERM to this process so
/// queued or silent remote foreground jobs cancel when the SSH connection drops.
pub fn watch_stdout_hup() {
    watch_stdout_hup_with(|| unsafe {
        libc::kill(libc::getpid(), libc::SIGTERM);
    });
}

/// Marker printed by the remote `sh -c` wrapper right before `exec ration _rpc`, separating
/// login-shell profile output (including unterminated or JSON banners) from RPC replies.
const RPC_START_MARKER: &str = "ration-rpc-start";

/// Line printed before the first reply by `ration _rpc --persistent`, letting clients tell
/// on the first response whether the remote supports a persistent session.
pub const PERSISTENT_RPC_MARKER: &str = "ration-rpc-v1";

const WATCH_SSH_PRE_OPTS: &[&str] = &[
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "ForwardX11=no",
    "-o",
    "ForwardAgent=no",
    "-o",
    "ControlMaster=no",
    "-o",
    "BatchMode=yes",
    "-o",
    "LogLevel=ERROR",
];
const MAX_PREAMBLE_LINES: usize = 256;
const MAX_SSH_STDERR_BYTES: usize = 16 * 1024;
const STOP_POLL_SLICE: Duration = Duration::from_millis(50);
const SILENT_EXIT255_MIN_BACKOFF_SECS: f64 = 15.0;

/// Match OpenSSH exit-255 stderr phrases indicating permanent auth/host-key/config failures.
fn is_fatal_ssh_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "permission denied (",
        "permission denied.",
        "host key verification failed",
        "too many authentication failures",
        "authentication failed",
        "bad configuration option",
        "cannot execute command-line and remote command",
        "invalid time value",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Shared stop flag that wakes waiting workers immediately.
#[derive(Default)]
pub struct StopToken {
    stopped: Mutex<bool>,
    cv: Condvar,
}

impl StopToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&self) {
        *self.stopped.lock().unwrap() = true;
        self.cv.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        *self.stopped.lock().unwrap()
    }

    /// Wait up to `dur` or until `stop()` is called. Returns `true` if stopped.
    pub fn wait_timeout(&self, dur: Duration) -> bool {
        let guard = self.stopped.lock().unwrap();
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, dur, |stopped| !*stopped)
            .unwrap();
        *guard
    }
}

fn build_ssh_command(host_cfg: &config::HostConfig, remote_cmd: &str, watch_rpc: bool) -> Command {
    let mut cmd = Command::new("ssh");
    if watch_rpc {
        // Put `-o` guards before `ssh_args` (OpenSSH uses first-match-wins for `-o` options).
        cmd.args(WATCH_SSH_PRE_OPTS);
    }
    // Put configured ssh_args before the remaining defaults so users can override timeouts and
    // ports (and LogLevel on one-shot calls), and pass `-T` so `RequestTTY force` in ~/.ssh/config
    // cannot corrupt binary framing or RPC JSON.
    cmd.args(&host_cfg.ssh_args).args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "LogLevel=ERROR",
        "-T",
    ]);
    if watch_rpc {
        // Also disable short-flag `-A`/`-X` overrides (OpenSSH short flags overwrite `-o` options).
        cmd.args(["-a", "-x"]);
    }
    cmd.arg("--").arg(&host_cfg.ssh_target).arg(remote_cmd);
    cmd
}

struct ChildWatchdog {
    state: Arc<(Mutex<(bool, bool)>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
    dur: Duration,
}

impl ChildWatchdog {
    fn spawn(pid: u32, dur: Duration) -> Self {
        let state = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let state_bg = Arc::clone(&state);
        let handle = thread::spawn(move || {
            let (lock, cv) = &*state_bg;
            let guard = lock.lock().unwrap();
            let (mut guard, res) = cv.wait_timeout_while(guard, dur, |s| !s.0).unwrap();
            if !guard.0 && res.timed_out() {
                guard.1 = true;
                drop(guard);
                sys::signal_pid(pid, libc::SIGTERM);
                thread::sleep(Duration::from_millis(500));
                let guard = lock.lock().unwrap();
                if !guard.0 {
                    drop(guard);
                    sys::signal_pid(pid, libc::SIGKILL);
                }
            }
        });
        Self {
            state,
            handle: Some(handle),
            dur,
        }
    }

    fn stop(&mut self) -> Option<Duration> {
        let handle = self.handle.take()?;
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap();
        guard.0 = true;
        let timed_out = guard.1.then_some(self.dur);
        cv.notify_all();
        drop(guard);
        let _ = handle.join();
        timed_out
    }
}

impl Drop for ChildWatchdog {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn format_ssh_failure(
    host_name: &str,
    ssh_target: &str,
    status: Option<ExitStatus>,
    stderr: &str,
) -> String {
    let status_desc = match status.map(|s| (s.code(), s.signal())) {
        Some((Some(code), _)) => format!("exit {code}"),
        Some((None, Some(sig))) => format!("killed by signal {sig}"),
        _ => "terminated".to_string(),
    };
    let hint = if status.and_then(|s| s.code()) == Some(127)
        || (stderr.contains("not found") && stderr.contains("ration"))
    {
        " (hint: install `ration` on the remote host from https://github.com/jzluo/rationd#install, or set `ration_bin` in config)"
    } else {
        ""
    };
    if stderr.is_empty() {
        format!("remote host '{host_name}' ({ssh_target}) failed ({status_desc}){hint}")
    } else {
        format!("remote host '{host_name}' ({ssh_target}) failed ({status_desc}): {stderr}{hint}")
    }
}

fn send_remote_with_timeout(
    cfg: &EffectiveConfig,
    host_name: &str,
    req: &Request,
    timeout: Option<Duration>,
) -> Result<Response, String> {
    let host_cfg = cfg.resolve_host(host_name)?;
    let ration_bin = host_cfg.ration_bin.as_deref().unwrap_or("ration");
    let remote_cmd = build_remote_posix_cmd(ration_bin, &["_rpc".to_string()], None, false);

    let mut cmd = build_ssh_command(&host_cfg, &remote_cmd, false);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to invoke ssh for host '{host_name}': {e}"))?;

    let mut watchdog = timeout.map(|dur| ChildWatchdog::spawn(child.id(), dur));

    let mut payload =
        serde_json::to_string(req).map_err(|e| format!("failed to serialize request: {e}"))?;
    payload.push('\n');

    if let Some(mut stdin) = child.stdin.take()
        && let Err(e) = stdin.write_all(payload.as_bytes())
        && e.kind() != ErrorKind::BrokenPipe
    {
        let _ = child.wait();
        return Err(format!("failed to write request to ssh '{host_name}': {e}"));
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("ssh wait failed for '{host_name}': {e}"));

    if let Some(dur) = watchdog.as_mut().and_then(ChildWatchdog::stop) {
        return Err(format!(
            "timed out waiting for remote host '{host_name}' ({}) after {}s",
            host_cfg.ssh_target,
            dur.as_secs()
        ));
    }

    let output = output?;
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let stderr_str = String::from_utf8_lossy(&output.stderr);

    // Scan from the end so any stray stdout lines from remote shell profiles don't break RPC parsing.
    if let Some(resp) = stdout_str
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find_map(|l| serde_json::from_str::<Response>(l).ok())
    {
        return Ok(resp);
    }

    Err(format_ssh_failure(
        host_name,
        &host_cfg.ssh_target,
        Some(output.status),
        stderr_str.trim(),
    ))
}

pub enum RpcError {
    Cancelled,
    /// Permanent SSH auth, host-key, config, missing-binary, or protocol-skew error.
    Fatal(String),
    /// Transient failure with a minimum retry delay (e.g. silent exit 255 under `-q`).
    Transient {
        msg: String,
        min_backoff_secs: f64,
    },
}

type StderrCapture = Arc<(Mutex<(Vec<u8>, bool)>, Condvar)>;

/// Long-lived `ssh ... ration _rpc --persistent` session shared across watch polls.
pub struct RemoteRpcSession {
    host_name: String,
    ssh_target: String,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: mpsc::Receiver<Result<Vec<u8>, String>>,
    stderr: StderrCapture,
    connected_at: Instant,
    seen_start: bool,
    persistent: bool,
    responses_received: u64,
    exited: Option<ExitStatus>,
    reaped: bool,
}

impl RemoteRpcSession {
    pub fn connect(cfg: &EffectiveConfig, host_name: &str) -> Result<Self, RpcError> {
        let host_cfg = cfg.resolve_host(host_name).map_err(RpcError::Fatal)?;
        let ration_bin = host_cfg.ration_bin.as_deref().unwrap_or("ration");
        let args = ["_rpc".to_string(), "--persistent".to_string()];
        let remote_cmd = build_remote_posix_cmd(ration_bin, &args, None, true);

        let mut cmd = build_ssh_command(&host_cfg, &remote_cmd, true);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Put ssh in its own process group so teardown also kills ProxyCommand children and closes pipes.
        sys::configure_child_process(&mut cmd, false, &[], None);

        let mut child = cmd.spawn().map_err(|e| {
            let msg = format!("failed to invoke ssh for host '{host_name}': {e}");
            if e.kind() == ErrorKind::NotFound {
                RpcError::Fatal(msg)
            } else {
                RpcError::Transient {
                    msg,
                    min_backoff_secs: 0.0,
                }
            }
        })?;
        let mut stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr_pipe = child.stderr.take().unwrap();

        let mut fail_spawn = |label: &str, e: std::io::Error| {
            drop(stdin.take());
            sys::signal_pgrp(child.id(), libc::SIGKILL);
            let _ = child.wait();
            RpcError::Transient {
                msg: format!("failed to start ssh {label} reader for '{host_name}': {e}"),
                min_backoff_secs: 0.0,
            }
        };

        let (stdout_tx, stdout_rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(2);
        if let Err(e) = thread::Builder::new()
            .name("ration-rpc-stdout".to_string())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_bounded_byte_line(&mut reader, MAX_WIRE_LINE_BYTES) {
                        Ok(Some(line)) => {
                            if stdout_tx.send(Ok(line)).is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            let _ = stdout_tx.send(Err(e.to_string()));
                            break;
                        }
                    }
                }
            })
        {
            return Err(fail_spawn("stdout", e));
        }

        let stderr = Arc::new((Mutex::new((Vec::new(), false)), Condvar::new()));
        let stderr_bg = Arc::clone(&stderr);
        if let Err(e) = thread::Builder::new()
            .name("ration-rpc-stderr".to_string())
            .spawn(move || {
                let mut pipe = stderr_pipe;
                let mut chunk = [0u8; 4096];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut guard = stderr_bg.0.lock().unwrap();
                            guard.0.extend_from_slice(&chunk[..n]);
                            if guard.0.len() > MAX_SSH_STDERR_BYTES {
                                let drop_n = guard.0.len() - MAX_SSH_STDERR_BYTES;
                                guard.0.drain(..drop_n);
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                stderr_bg.0.lock().unwrap().1 = true;
                stderr_bg.1.notify_all();
            })
        {
            return Err(fail_spawn("stderr", e));
        }

        Ok(Self {
            host_name: host_name.to_string(),
            ssh_target: host_cfg.ssh_target,
            child,
            stdin,
            stdout_rx,
            stderr,
            connected_at: Instant::now(),
            seen_start: false,
            persistent: false,
            responses_received: 0,
            exited: None,
            reaped: false,
        })
    }

    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    pub fn responses_received(&self) -> u64 {
        self.responses_received
    }

    pub fn connected_elapsed(&self) -> Duration {
        self.connected_at.elapsed()
    }

    pub fn close(mut self, grace: Duration, stop: Option<&StopToken>) {
        self.terminate_and_reap(grace, stop);
    }

    pub fn poll_status(
        &mut self,
        timeout: Duration,
        stop: &StopToken,
    ) -> Result<Response, RpcError> {
        if stop.is_stopped() {
            return Err(RpcError::Cancelled);
        }

        let deadline = Instant::now() + timeout;
        let mut payload = serde_json::to_string(&Request::Status {})
            .map_err(|e| RpcError::Fatal(format!("failed to serialize status request: {e}")))?;
        payload.push('\n');

        // Abort if an unsolicited stdout line or EOF arrived while idle so replies cannot desync.
        if self.responses_received > 0
            && !matches!(self.stdout_rx.try_recv(), Err(mpsc::TryRecvError::Empty))
        {
            return Err(self.finish_eof_error(stop));
        }

        let stdin = self.stdin.as_mut().expect("poll_status on closed session");
        if stdin
            .write_all(payload.as_bytes())
            .and_then(|()| stdin.flush())
            .is_err()
        {
            return Err(self.finish_eof_error(stop));
        }

        let mut skipped_preamble = 0usize;

        loop {
            if stop.is_stopped() {
                return Err(RpcError::Cancelled);
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(RpcError::Transient {
                    msg: format!(
                        "timed out waiting for remote host '{}' ({}) after {}s",
                        self.host_name,
                        self.ssh_target,
                        timeout.as_secs()
                    ),
                    min_backoff_secs: 0.0,
                });
            };

            match self.stdout_rx.recv_timeout(STOP_POLL_SLICE.min(rem)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(self.finish_eof_error(stop));
                }
                Ok(Err(msg)) => {
                    return Err(RpcError::Transient {
                        msg: format!(
                            "remote host '{}' ({}) failed: {msg}",
                            self.host_name, self.ssh_target
                        ),
                        min_backoff_secs: 0.0,
                    });
                }
                Ok(Ok(line)) => {
                    let trimmed = line.trim_ascii();
                    if !self.seen_start {
                        if trimmed == RPC_START_MARKER.as_bytes() {
                            self.seen_start = true;
                            skipped_preamble = 0;
                            continue;
                        }
                        if skipped_preamble < MAX_PREAMBLE_LINES {
                            skipped_preamble += 1;
                            continue;
                        }
                        return Err(RpcError::Transient {
                            msg: format!(
                                "too much preamble output from remote host '{}' ({}) before RPC start",
                                self.host_name, self.ssh_target
                            ),
                            min_backoff_secs: 0.0,
                        });
                    }
                    if trimmed.is_empty() {
                        if self.responses_received == 0 && skipped_preamble < MAX_PREAMBLE_LINES {
                            skipped_preamble += 1;
                            continue;
                        }
                        return Err(RpcError::Transient {
                            msg: format!(
                                "unexpected empty output from remote host '{}' ({})",
                                self.host_name, self.ssh_target
                            ),
                            min_backoff_secs: 0.0,
                        });
                    }
                    if self.responses_received == 0
                        && !self.persistent
                        && trimmed == PERSISTENT_RPC_MARKER.as_bytes()
                    {
                        self.persistent = true;
                        continue;
                    }
                    if let Ok(resp) = serde_json::from_slice::<Response>(trimmed) {
                        self.stderr.0.lock().unwrap().0.clear();
                        self.responses_received += 1;
                        return Ok(resp);
                    }
                    let is_json_obj = trimmed.starts_with(b"{")
                        && serde_json::from_slice::<serde_json::Value>(trimmed)
                            .is_ok_and(|v| v.is_object());
                    if self.responses_received == 0
                        && !self.persistent
                        && !is_json_obj
                        && skipped_preamble < MAX_PREAMBLE_LINES
                    {
                        skipped_preamble += 1;
                        continue;
                    }
                    if self.responses_received == 0 && is_json_obj {
                        return Err(RpcError::Fatal(format!(
                            "unexpected response from remote host '{}' ({}) ({} bytes; try upgrading local ration)",
                            self.host_name,
                            self.ssh_target,
                            trimmed.len()
                        )));
                    }
                    return Err(RpcError::Transient {
                        msg: format!(
                            "unexpected output from remote host '{}' ({}) ({} bytes)",
                            self.host_name,
                            self.ssh_target,
                            trimmed.len()
                        ),
                        min_backoff_secs: 0.0,
                    });
                }
            }
        }
    }

    fn read_stderr(&self) -> String {
        let guard = self.stderr.0.lock().unwrap();
        let (guard, _) = self
            .stderr
            .1
            .wait_timeout_while(guard, Duration::from_millis(50), |(_, eof)| !*eof)
            .unwrap();
        String::from_utf8_lossy(&guard.0).trim().to_string()
    }

    fn finish_eof_error(&mut self, stop: &StopToken) -> RpcError {
        self.terminate_and_reap(Duration::from_millis(500), Some(stop));
        if stop.is_stopped() {
            return RpcError::Cancelled;
        }
        let stderr = self.read_stderr();
        let msg = format_ssh_failure(&self.host_name, &self.ssh_target, self.exited, &stderr);
        let code = self.exited.and_then(|s| s.code());
        if code == Some(127) || (code == Some(255) && is_fatal_ssh_stderr(&stderr)) {
            return RpcError::Fatal(msg);
        }
        // If `-q` or `-E` silenced ssh stderr on a pre-handshake exit 255, start with a longer
        // backoff in case the hidden error is an auth failure.
        let min_backoff_secs =
            if code == Some(255) && stderr.is_empty() && self.responses_received == 0 {
                SILENT_EXIT255_MIN_BACKOFF_SECS
            } else {
                0.0
            };
        RpcError::Transient {
            msg,
            min_backoff_secs,
        }
    }

    fn terminate_and_reap(&mut self, grace: Duration, stop: Option<&StopToken>) {
        self.stdin.take();
        if self.reaped {
            return;
        }
        self.reaped = true;
        let pid = self.child.id();
        let mut state = sys::child_wait_state(pid);
        if state == sys::ChildWaitState::Running && !grace.is_zero() {
            let deadline = Instant::now() + grace;
            while Instant::now() < deadline && !stop.is_some_and(StopToken::is_stopped) {
                state = sys::child_wait_state(pid);
                if state != sys::ChildWaitState::Running {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        if state == sys::ChildWaitState::Running {
            sys::signal_pgrp(pid, libc::SIGTERM);
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                state = sys::child_wait_state(pid);
                if state != sys::ChildWaitState::Running {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        if state != sys::ChildWaitState::Gone {
            // The child is still alive or an unreaped zombie, so `pid` cannot have been reused yet.
            sys::signal_pgrp(pid, libc::SIGKILL);
            if let Ok(status) = self.child.wait() {
                self.exited = Some(status);
            }
        }
    }
}

impl Drop for RemoteRpcSession {
    fn drop(&mut self) {
        let grace = if self.responses_received > 0 {
            Duration::from_millis(200)
        } else {
            Duration::ZERO
        };
        self.terminate_and_reap(grace, None);
    }
}

pub fn all_host_names(cfg: &EffectiveConfig) -> Vec<String> {
    let mut names = vec!["local".to_string()];
    for h in cfg.hosts.keys() {
        if h != "local" {
            names.push(h.clone());
        }
    }
    names
}

/// Query status across local + all configured hosts in parallel.
pub fn status_all_hosts(cfg: &EffectiveConfig) -> BTreeMap<String, Result<StatusSnapshot, String>> {
    let names = all_host_names(cfg);

    let mut handles = Vec::with_capacity(names.len());
    for name in names {
        let cfg_clone = cfg.clone();
        handles.push(thread::spawn(move || {
            let res = if name == "local" {
                status_local_no_autostart(&cfg_clone, None)
            } else {
                match send_remote_with_timeout(
                    &cfg_clone,
                    &name,
                    &Request::Status {},
                    Some(Duration::from_secs(20)),
                ) {
                    Ok(Response::Status(snap)) => Ok(snap),
                    Ok(Response::Error { message }) => Err(message),
                    Ok(_) => Err("unexpected response from remote host".to_string()),
                    Err(e) => Err(e),
                }
            };
            (name, res)
        }));
    }

    let mut out = BTreeMap::new();
    for h in handles {
        if let Ok((name, res)) = h.join() {
            out.insert(name, res);
        }
    }
    out
}

pub struct OuterJob {
    id: Option<JobId>,
    exclusive: bool,
    effective_cpus: Option<u32>,
    locks: Vec<String>,
}

impl OuterJob {
    fn unknown() -> Self {
        Self {
            id: None,
            exclusive: false,
            effective_cpus: None,
            locks: Vec::new(),
        }
    }

    pub fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    fn holds_lock(&self, name: &str) -> bool {
        self.locks.iter().any(|l| l == name)
    }

    fn label(&self) -> String {
        if let Some(id) = self.id {
            format!("job #{id}")
        } else if let Some(id) = config::env_non_empty("RATION_JOB_ID") {
            format!("job #{id}")
        } else {
            "a ration job".to_string()
        }
    }

    pub fn warn_ignored(&self, flags: &str) {
        eprintln!(
            "[ration] warning: {flags} ignored (already inside {})",
            self.label()
        );
    }
}

/// Return the active enclosing job when `RATION_HELD` is set, or an unknown outer job when
/// `RATION_JOB_ID` is absent or the daemon check errors.
pub fn inside_live_job(cfg: &EffectiveConfig) -> Option<OuterJob> {
    if !config::env_is_truthy("RATION_HELD") || !outer_job_matches_daemon(cfg) {
        return None;
    }
    let Some(job_id) = current_outer_job_id_for(cfg) else {
        return Some(OuterJob::unknown());
    };
    let req = Request::Wait {
        job_id,
        timeout_secs: Some(0),
        waiter: None,
        admin_token: None,
    };
    match send_local_if_running(cfg, &req) {
        Ok(Some(Response::WaitResult {
            finished: false,
            job,
            ..
        })) => Some(OuterJob {
            id: Some(job.id),
            exclusive: job.mode.is_exclusive(),
            effective_cpus: Some(job.effective_cpus),
            locks: job.locks,
        }),
        Ok(Some(Response::WaitResult { finished: true, .. })) => None,
        Ok(Some(Response::Error { message })) if message.contains("not found") => None,
        Ok(None) => None,
        _ => Some(OuterJob::unknown()),
    }
}

fn finish_direct(
    res: std::io::Result<i32>,
    prog: Option<&str>,
    is_shell: bool,
) -> Result<i32, String> {
    match res {
        Ok(code) => Ok(code),
        Err(e) => {
            eprintln!(
                "[ration] error: {}",
                runner::format_spawn_error(prog, is_shell, &e)
            );
            Ok(127)
        }
    }
}

pub fn run_local_foreground(cfg: &EffectiveConfig, opts: &RunOptions) -> Result<i32, String> {
    let cwd_path = opts.cwd.as_deref().map(Path::new);
    // Defer `--cwd` validation whenever a serialized or upstream job may create the directory
    // before this job starts.
    let skip_cwd_preflight = !opts.after.is_empty()
        || !opts.after_any.is_empty()
        || opts.mode.is_exclusive()
        || !opts.locks.is_empty();
    // Skip executable preflight when the executable may be produced by an upstream job
    // (--after/--after-any) or a running build being drained/serialized (--exclusive/--lock) via
    // an explicit path containing `/`. Bare command typos still fail fast without queueing.
    let skip_cmd_preflight = !opts.after.is_empty()
        || !opts.after_any.is_empty()
        || ((opts.mode.is_exclusive() || !opts.locks.is_empty())
            && opts.argv.first().is_some_and(|p| p.contains('/')));
    if !skip_cwd_preflight
        && let Some(dir) = cwd_path
        && !dir.as_os_str().is_empty()
        && let Err(e) = runner::validate_cwd(dir)
    {
        eprintln!("[ration] error: {e}");
        return Ok(127);
    }
    if opts.shell.is_none()
        && !skip_cmd_preflight
        && let Some(prog) = opts.argv.first()
        && !runner::command_exists(prog, cwd_path, &opts.set_env)
    {
        eprintln!("[ration] error: {}", runner::format_command_not_found(prog));
        return Ok(127);
    }

    if let Some(outer) = inside_live_job(cfg) {
        let inside = outer.label();
        if opts.mode.is_exclusive() && !outer.is_exclusive() {
            return Err(format!(
                "cannot honor --exclusive inside {inside}; start the outer job with --exclusive or use `ration submit --exclusive`"
            ));
        }
        if !opts.locks.is_empty() {
            let mut missing = Vec::new();
            for lock in &opts.locks {
                if !outer.holds_lock(lock) && !missing.contains(&lock.as_str()) {
                    missing.push(lock.as_str());
                }
            }
            if !missing.is_empty() {
                let list = missing.join(",");
                return Err(format!(
                    "cannot honor --lock {list} inside {inside}; pass --lock {list} on the outer job or use `ration submit --lock {list}`"
                ));
            }
        }
        if !opts.after.is_empty() || !opts.after_any.is_empty() {
            let flag = match (!opts.after.is_empty(), !opts.after_any.is_empty()) {
                (true, true) => "--after, --after-any",
                (true, false) => "--after",
                (false, true) => "--after-any",
                (false, false) => unreachable!(),
            };
            return Err(format!(
                "cannot honor {flag} inside {inside}; wait for dependencies with `ration wait <id>` or use `ration submit`"
            ));
        }
        let mut ignored = Vec::new();
        if let Mode::Shared { cpus: Some(req) } | Mode::Exclusive { cpus: Some(req) } = opts.mode
            && outer.effective_cpus != Some(req)
        {
            ignored.push("-c/--cpus");
        }
        if opts.mem_mb > 0 {
            ignored.push("--mem");
        }
        if opts.time_limit_secs.is_some() {
            ignored.push("--time-limit");
        }
        if !ignored.is_empty() {
            outer.warn_ignored(&ignored.join(", "));
        }
        return finish_direct(
            runner::run_foreground_nested(
                cwd_path,
                &opts.argv,
                opts.shell.as_deref(),
                &opts.set_env,
            ),
            opts.argv.first().map(String::as_str),
            opts.shell.is_some(),
        );
    }

    let cwd_str = opts.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    });
    let cmd_str = opts.shell.clone().unwrap_or_else(|| opts.argv.join(" "));
    let label = if opts.label.is_empty() {
        cmd_str.clone()
    } else {
        opts.label.clone()
    };

    let req = Request::Acquire {
        mode: opts.mode,
        priority: opts.priority,
        label,
        cwd: cwd_str,
        cmd: cmd_str,
        client_pid: std::process::id(),
        mem_mb: opts.mem_mb,
        locks: opts.locks.clone(),
        after: opts.after.clone(),
        after_any: opts.after_any.clone(),
        time_limit_secs: opts.time_limit_secs,
    };

    if !cfg.config_errors.is_empty() {
        return Err(format!(
            "invalid configuration: {}",
            cfg.config_errors.join("; ")
        ));
    }

    let can_fallback = !opts.mode.is_exclusive()
        && opts.locks.is_empty()
        && opts.after.is_empty()
        && opts.after_any.is_empty()
        && opts.time_limit_secs.is_none();

    // Retry once if our initial connect+acquire raced an idle-exiting daemon closing its socket.
    let (mut stream, mut reader, first_resp) = {
        let mut attempt = 0;
        loop {
            let mut s = match connect_or_start(cfg) {
                Ok(s) => s,
                Err(e) if can_fallback => {
                    eprintln!(
                        "[ration] warning: daemon unavailable ({e}); running without scheduling"
                    );
                    let Mode::Shared { cpus } = opts.mode else {
                        unreachable!("can_fallback excludes exclusive mode");
                    };
                    let ceiling = cfg.max_cpus.max(1);
                    let effective_cpus = match cpus.or(cfg.default_cpus) {
                        Some(0) => 0,
                        Some(req) => req.clamp(1, ceiling),
                        None => ceiling,
                    };
                    let explicit_cpu_cap = match cpus {
                        Some(n) => n > 0,
                        None => cfg.default_cpus.is_some_and(|d| d > 0),
                    };
                    let assigned_cpus = cfg.cpu_pool_ids.as_slice();
                    #[cfg(target_os = "linux")]
                    let fallback_ceiling = sys::detect_allowed_cpus();
                    #[cfg(not(target_os = "linux"))]
                    let fallback_ceiling: Vec<u32> = Vec::new();
                    let cpu_quota_cpus = runner::compute_cpu_quota_cpus(
                        effective_cpus,
                        cfg.hardware.total_cpus,
                        assigned_cpus,
                        &fallback_ceiling,
                    );
                    let spec = SpawnSpec {
                        job_id: None,
                        daemon_socket: None,
                        mode: opts.mode,
                        effective_cpus,
                        explicit_cpu_cap,
                        host_total_cpus: cfg.hardware.total_cpus,
                        assigned_cpus,
                        cpu_quota_cpus,
                        cpu_quota_default: cfg.cpu_quota_file,
                        mem_mb: opts.mem_mb,
                        qos: config::ResolvedQos::None,
                        env_caps: opts.env_caps,
                        cwd: cwd_path,
                        argv: &opts.argv,
                        shell: opts.shell.as_deref(),
                        env: None,
                        set_env: &opts.set_env,
                    };
                    let res = runner::prepare_foreground(&spec).and_then(|prepared| {
                        if !opts.quiet
                            && let Some(w) = prepared.warning()
                        {
                            sys::write_stderr_best_effort(
                                &format!("[ration] warning: {w}\n"),
                                None,
                            );
                        }
                        runner::run_prepared_foreground(
                            prepared,
                            spec.env,
                            spec.set_env,
                            |_, _, _| {},
                            || {},
                        )
                    });
                    return finish_direct(
                        res,
                        opts.argv.first().map(String::as_str),
                        opts.shell.is_some(),
                    );
                }
                Err(e) => return Err(e),
            };
            match write_request(&mut s, &req) {
                Ok(()) => {}
                Err(WireError::Disconnected(_)) if attempt == 0 => {
                    attempt += 1;
                    continue;
                }
                Err(e) => return Err(e.into_string()),
            }
            let rc = s
                .try_clone()
                .map_err(|e| format!("socket clone failed: {e}"))?;
            let mut r = BufReader::new(rc);
            match read_response(&mut r) {
                Ok(Response::Retry) if attempt == 0 => {
                    attempt += 1;
                    continue;
                }
                Ok(Response::Retry) => {
                    return Err("ration daemon exited while handling request".to_string());
                }
                Ok(resp) => break (s, r, resp),
                Err(WireError::Disconnected(_)) if attempt == 0 => {
                    attempt += 1;
                    continue;
                }
                Err(e) => return Err(e.into_string()),
            }
        }
    };

    let mut next_resp = Some(first_resp);
    let wait_deadline = opts
        .max_wait_secs
        .and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
    let mut last_blocker: Option<String> = None;
    let (job_id, effective_cpus, assigned_cpus, granted_qos, explicit_cpu_cap) = loop {
        let resp = match next_resp.take() {
            Some(r) => r,
            None => match wait_deadline {
                Some(dl) => match read_response_until(&stream, &mut reader, dl) {
                    Ok(Some(r)) => r,
                    Ok(None) => {
                        let secs = opts.max_wait_secs.unwrap_or(0);
                        let why = last_blocker
                            .as_deref()
                            .map(|w| format!(" (waiting on {w})"))
                            .unwrap_or_default();
                        drop(reader);
                        drop(stream);
                        sys::write_stderr_best_effort(
                            &format!("[ration] error: gave up after {secs}s in the queue{why}\n"),
                            None,
                        );
                        return Ok(124);
                    }
                    Err(e) => return Err(e.into_string()),
                },
                None => read_response(&mut reader).map_err(WireError::into_string)?,
            },
        };
        match resp {
            Response::Queued {
                job_id,
                position,
                waiting_on,
            } => {
                last_blocker = waiting_on;
                if !opts.quiet {
                    let why = last_blocker
                        .as_deref()
                        .map(|w| format!(", waiting on {w}"))
                        .unwrap_or_default();
                    sys::write_stderr_best_effort(
                        &format!("[ration] queued #{job_id} (pos {position}{why})\n"),
                        Some(stream.as_raw_fd()),
                    );
                }
            }
            Response::Granted {
                job_id,
                effective_cpus,
                assigned_cpus,
                qos,
                explicit_cpu_cap,
            } => {
                break (job_id, effective_cpus, assigned_cpus, qos, explicit_cpu_cap);
            }
            Response::Cancelled { job_id, reason } => {
                if !opts.quiet {
                    sys::write_stderr_best_effort(
                        &format!("[ration] job #{job_id} cancelled: {reason}\n"),
                        None,
                    );
                }
                return Ok(130);
            }
            Response::Error { message } => return Err(message),
            other => return Err(format!("unexpected daemon response: {other:?}")),
        }
    };

    if !opts.quiet
        && let Mode::Shared { cpus: Some(n) } | Mode::Exclusive { cpus: Some(n) } = opts.mode
        && effective_cpus < n
    {
        sys::write_stderr_best_effort(
            &format!("[ration] requested {n} CPUs, granted {effective_cpus}\n"),
            Some(stream.as_raw_fd()),
        );
    }

    // Check for cancellation before exclusive load sampling so a cancelled lease aborts
    // immediately.
    if lease_cancelled_before_spawn(&stream, &mut reader, opts.quiet) {
        return Ok(130);
    }

    // Never widen beyond the caller's kernel-allowed CPU affinity mask.
    #[cfg(target_os = "linux")]
    let caller_ceiling = sys::detect_allowed_cpus();
    #[cfg(not(target_os = "linux"))]
    let caller_ceiling: Vec<u32> = Vec::new();
    #[cfg(target_os = "linux")]
    let assigned_cpus = if !assigned_cpus.is_empty() {
        match constrain_assigned_cpus_for_caller(assigned_cpus, &caller_ceiling) {
            Ok(cpus) => cpus,
            Err(msg) => {
                let _ = write_request(&mut stream, &Request::Release { exit_code: None });
                return Err(msg);
            }
        }
    } else {
        assigned_cpus
    };

    if !opts.quiet && opts.mode.is_exclusive() {
        let warning = crate::load::sample_host_load(&assigned_cpus)
            .as_ref()
            .and_then(crate::load::external_busy_warning);
        if let Some(w) = warning {
            sys::write_stderr_best_effort(
                &format!("[ration] warning: {w}\n"),
                Some(stream.as_raw_fd()),
            );
        }
    }

    // Check before command preparation so a cancel arriving during sampling skips quota preflight.
    if lease_cancelled_before_spawn(&stream, &mut reader, opts.quiet) {
        return Ok(130);
    }

    let cpu_quota_cpus = runner::compute_cpu_quota_cpus(
        effective_cpus,
        cfg.hardware.total_cpus,
        &assigned_cpus,
        &caller_ceiling,
    );

    let spec = SpawnSpec {
        job_id: Some(job_id),
        daemon_socket: Some(&cfg.socket_path),
        mode: opts.mode,
        effective_cpus,
        explicit_cpu_cap,
        host_total_cpus: cfg.hardware.total_cpus,
        assigned_cpus: &assigned_cpus,
        cpu_quota_cpus,
        cpu_quota_default: cfg.cpu_quota_file,
        mem_mb: opts.mem_mb,
        qos: granted_qos,
        env_caps: opts.env_caps,
        cwd: cwd_path,
        argv: &opts.argv,
        shell: opts.shell.as_deref(),
        env: None,
        set_env: &opts.set_env,
    };

    // Prepare command (including systemd quota preflight) before the final cancel check so a
    // cancel or forced daemon stop arriving during preflight aborts without spawning.
    let prepared = match runner::prepare_foreground(&spec) {
        Ok(p) => p,
        Err(e) => {
            if lease_cancelled_before_spawn(&stream, &mut reader, opts.quiet) {
                return Ok(130);
            }
            if write_request(
                &mut stream,
                &Request::Release {
                    exit_code: Some(127),
                },
            )
            .is_err()
            {
                let _ = stream.shutdown(Shutdown::Both);
            }
            eprintln!(
                "[ration] error: {}",
                runner::format_spawn_error(
                    opts.argv.first().map(String::as_str),
                    opts.shell.is_some(),
                    &e,
                )
            );
            return Ok(127);
        }
    };
    if lease_cancelled_before_spawn(&stream, &mut reader, opts.quiet) {
        return Ok(130);
    }
    if !opts.quiet
        && let Some(w) = prepared.warning()
    {
        sys::write_stderr_best_effort(
            &format!("[ration] warning: {w}\n"),
            Some(stream.as_raw_fd()),
        );
    }

    #[derive(Default)]
    struct LeaseWatchState {
        child_pid: Option<u32>,
        child_start_time: Option<u64>,
        child_sid: Option<u32>,
        exited: bool,
        killing: bool,
    }

    // Watch the lease socket while the child runs: for cross-PID-namespace clients (where the
    // daemon cannot verify `RegisterPid`), a live `Response::Cancelled` drives local teardown.
    // For same-PID-namespace leases the daemon owns teardown and sends `Response::Cancelled` in
    // the `Release` reply after `exited` is already true.
    let watch_state = Arc::new((Mutex::new(LeaseWatchState::default()), Condvar::new()));
    let watch_state_thread = Arc::clone(&watch_state);
    let lease_reader = thread::spawn(move || {
        let mut cancelled: Option<(JobId, String)> = None;
        let mut killed = false;
        while let Ok(resp) = read_response(&mut reader) {
            if let Response::Cancelled { job_id, reason } = resp {
                cancelled.get_or_insert((job_id, reason));
                if !killed {
                    killed = true;
                    let (lock, cv) = &*watch_state_thread;
                    let mut st = lock.lock().unwrap();
                    while st.child_pid.is_none() && !st.exited {
                        st = cv.wait(st).unwrap();
                    }
                    let target = if !st.exited {
                        st.killing = true;
                        st.child_pid
                            .map(|pid| (pid, st.child_start_time, st.child_sid))
                    } else {
                        None
                    };
                    drop(st);
                    if let Some((pid, start_time, sid)) = target {
                        sys::kill_job_graceful(
                            JobTarget {
                                root_pid: pid,
                                root_start_time: start_time,
                                root_sid: sid,
                                pinned: false,
                            },
                            Duration::from_secs(3),
                            None,
                            None,
                        );
                        let mut st = lock.lock().unwrap();
                        st.killing = false;
                        cv.notify_all();
                    }
                }
            }
        }
        cancelled
    });

    let mark_exited_and_wait = || {
        let (lock, cv) = &*watch_state;
        let mut st = lock.lock().unwrap();
        st.exited = true;
        cv.notify_all();
        while st.killing {
            st = cv.wait(st).unwrap();
        }
    };
    let run_res = runner::run_prepared_foreground(
        prepared,
        spec.env,
        spec.set_env,
        |child_pid, child_start_time, child_sid| {
            {
                let (lock, cv) = &*watch_state;
                let mut st = lock.lock().unwrap();
                st.child_pid = Some(child_pid);
                st.child_start_time = child_start_time;
                st.child_sid = child_sid;
                cv.notify_all();
            }
            let _ = write_request(&mut stream, &Request::RegisterPid { child_pid });
        },
        mark_exited_and_wait,
    );
    mark_exited_and_wait();

    let code = match run_res {
        Ok(c) => c,
        Err(e) => {
            if write_request(
                &mut stream,
                &Request::Release {
                    exit_code: Some(127),
                },
            )
            .is_err()
            {
                let _ = stream.shutdown(Shutdown::Both);
            }
            let _ = lease_reader.join();
            eprintln!(
                "[ration] error: {}",
                runner::format_spawn_error(
                    opts.argv.first().map(String::as_str),
                    opts.shell.is_some(),
                    &e,
                )
            );
            return Ok(127);
        }
    };

    if write_request(
        &mut stream,
        &Request::Release {
            exit_code: Some(code),
        },
    )
    .is_err()
    {
        let _ = stream.shutdown(Shutdown::Both);
    }
    if let Ok(Some((job_id, reason))) = lease_reader.join() {
        if !opts.quiet {
            eprintln!("[ration] job #{job_id} cancelled: {reason}");
        }
        if code == 0 {
            return Ok(130);
        }
    }
    Ok(code)
}

/// Run a foreground streaming command on a remote SSH host through its `ration` daemon
/// over a single SSH connection (sending options and `--env` secrets framed on SSH stdin).
pub fn run_remote_foreground(
    cfg: &EffectiveConfig,
    host_name: &str,
    opts: &RunOptions,
) -> Result<i32, String> {
    let host_cfg = cfg.resolve_host(host_name)?;
    let ration_bin = host_cfg.ration_bin.as_deref().unwrap_or("ration");

    let framed = encode_remote_run_payload(opts)?;
    let remote_cmd = build_remote_posix_cmd(ration_bin, &["_remote-run".to_string()], None, false);
    run_ssh_foreground(&host_cfg, host_name, &remote_cmd, Some(&framed))
}

/// Stream live stdout/stderr for a managed job locally until it finishes.
pub fn follow_local(
    cfg: &EffectiveConfig,
    job_id: JobId,
    stream_filter: LogStream,
    tail_lines: Option<usize>,
) -> Result<i32, String> {
    // Exit quietly with 141 (128 + SIGPIPE) if stdout's reader closes while the job is quiet.
    watch_stdout_hup_with(|| std::process::exit(141));

    let waiter = current_outer_job_id_for(cfg);

    let req = Request::Follow {
        job_id,
        stream: stream_filter,
        tail_lines,
        waiter,
        admin_token: read_admin_token(cfg),
    };

    // Retry once if the initial connect raced an idle-exiting daemon closing its socket.
    let (mut reader, first_resp) = {
        let mut attempt = 0;
        loop {
            let mut s = connect_or_start(cfg)?;
            match write_request(&mut s, &req) {
                Ok(()) => {}
                Err(WireError::Disconnected(_)) if attempt == 0 => {
                    attempt += 1;
                    continue;
                }
                Err(e) => return Err(e.into_string()),
            }
            let sent_at = Instant::now();
            let mut r = BufReader::new(s);
            match read_response(&mut r) {
                Ok(Response::Retry) if attempt == 0 => {
                    attempt += 1;
                    continue;
                }
                Ok(Response::Retry) => {
                    return Err("ration daemon exited while handling request".to_string());
                }
                Ok(resp) => break (r, resp),
                Err(WireError::Disconnected(_))
                    if attempt == 0 && sent_at.elapsed() < Duration::from_millis(250) =>
                {
                    attempt += 1;
                    continue;
                }
                Err(e) => return Err(e.into_string()),
            }
        }
    };

    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let mut next_resp = Some(first_resp);

    loop {
        let resp = match next_resp.take() {
            Some(r) => r,
            None => read_response(&mut reader).map_err(WireError::into_string)?,
        };
        match resp {
            Response::LogChunk { stream, data } => {
                let res = match stream {
                    LogStream::Stderr => stderr
                        .write_all(data.as_bytes())
                        .and_then(|_| stderr.flush()),
                    LogStream::Stdout | LogStream::Both => stdout
                        .write_all(data.as_bytes())
                        .and_then(|_| stdout.flush()),
                };
                if let Err(e) = res {
                    if e.kind() == ErrorKind::BrokenPipe {
                        return Ok(141);
                    }
                    return Err(format!("failed to write log output: {e}"));
                }
            }
            Response::LogEof {
                job_id,
                state,
                exit_code,
                cancel_reason,
            } => {
                if state == JobState::Cancelled {
                    match cancel_reason {
                        Some(reason) => eprintln!("[ration] job #{job_id} cancelled: {reason}"),
                        None => eprintln!("[ration] job #{job_id} cancelled"),
                    }
                }
                return Ok(state.terminal_exit_code(exit_code));
            }
            Response::Error { message } => return Err(message),
            other => return Err(format!("unexpected follow response: {other:?}")),
        }
    }
}

fn read_response_until(
    stream: &UnixStream,
    reader: &mut BufReader<UnixStream>,
    deadline: Instant,
) -> Result<Option<Response>, WireError> {
    if !reader.buffer().is_empty() {
        return read_response(reader).map(Some);
    }
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Ok(None);
        }
        let timeout_ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc == 0 {
            continue;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(WireError::Other(format!("poll failed: {err}")));
        }
        if (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            return read_response(reader).map(Some);
        }
    }
}

fn lease_cancelled_before_spawn(
    stream: &UnixStream,
    reader: &mut BufReader<UnixStream>,
    quiet: bool,
) -> bool {
    let ready = if !reader.buffer().is_empty() {
        true
    } else {
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
    };
    if ready {
        // The daemon sends only `Response::Cancelled` (or closes the socket) on an active lease
        // before spawn. Shut down the lease socket first so the daemon releases slots immediately
        // even if stderr is slow or backpressured.
        let msg = if let Ok(Response::Cancelled { job_id, reason }) = read_response(reader) {
            format!("[ration] job #{job_id} cancelled: {reason}\n")
        } else {
            "[ration] lease cancelled before command start\n".to_string()
        };
        let _ = stream.shutdown(Shutdown::Both);
        if !quiet {
            sys::write_stderr_best_effort(&msg, None);
        }
        return true;
    }
    false
}

/// Stream live logs from a remote SSH host via `ration logs <id> -f`.
pub fn follow_remote(
    cfg: &EffectiveConfig,
    host_name: &str,
    job_id: JobId,
    stream_filter: LogStream,
    tail_lines: Option<usize>,
) -> Result<i32, String> {
    let host_cfg = cfg.resolve_host(host_name)?;
    let ration_bin = host_cfg.ration_bin.as_deref().unwrap_or("ration");

    let mut remote_args = vec!["logs".to_string(), job_id.to_string(), "-f".to_string()];
    match stream_filter {
        LogStream::Stdout => remote_args.push("--stdout".to_string()),
        LogStream::Stderr => remote_args.push("--stderr".to_string()),
        LogStream::Both => {}
    }
    if let Some(n) = tail_lines {
        remote_args.push("--tail".to_string());
        remote_args.push(n.to_string());
    }

    let remote_cmd = build_remote_posix_cmd(ration_bin, &remote_args, Some(host_name), false);
    run_ssh_foreground(&host_cfg, host_name, &remote_cmd, None)
}

fn spawn_stdin_relay(
    mut ssh_stdin: std::process::ChildStdin,
    prefix: Vec<u8>,
) -> Option<(OwnedFd, thread::JoinHandle<()>)> {
    let (stop_rd, stop_wr) = sys::create_pipe(false, false).ok()?;
    let handle = thread::spawn(move || {
        // Write the framed payload inside the relay thread so large payloads (>64 KiB pipe buffer)
        // never block `child.wait()` if ssh exits early.
        if ssh_stdin.write_all(&prefix).is_err() || ssh_stdin.flush().is_err() {
            return;
        }
        // Do not read from a controlling TTY when running in a background process group (avoids SIGTTIN).
        let bg_tty = unsafe {
            libc::isatty(libc::STDIN_FILENO) == 1
                && libc::tcgetpgrp(libc::STDIN_FILENO) != libc::getpgrp()
        };
        if bg_tty {
            return;
        }

        let mut buf = [0u8; 8192];
        loop {
            let mut pfds = [
                libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_rd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if pfds[1].revents != 0 {
                break;
            }
            // On macOS XNU, `poll()` returns `POLLNVAL` for character devices like `/dev/null`
            // and `/dev/zero`; distinguish them from a genuinely closed fd 0 via `fcntl(F_GETFD)`.
            if (pfds[0].revents & libc::POLLNVAL) != 0
                && unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFD) } < 0
            {
                break;
            }
            if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
            {
                let n = unsafe {
                    libc::read(
                        libc::STDIN_FILENO,
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                    )
                };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if n == 0 {
                    break;
                }
                if ssh_stdin.write_all(&buf[..n as usize]).is_err() || ssh_stdin.flush().is_err() {
                    break;
                }
            }
        }
    });
    Some((stop_wr, handle))
}

fn run_ssh_foreground(
    host_cfg: &config::HostConfig,
    host_name: &str,
    remote_cmd: &str,
    stdin_prefix: Option<&[u8]>,
) -> Result<i32, String> {
    let mut cmd = build_ssh_command(host_cfg, remote_cmd, false);
    cmd.stdin(if stdin_prefix.is_some() {
        Stdio::piped()
    } else {
        Stdio::inherit()
    })
    .stdout(Stdio::inherit())
    .stderr(Stdio::inherit());

    // Keep ssh in ration's process group (not via TtyForegroundGuard) so Ctrl-C reaches both:
    // OpenSSH traps SIGINT and exits 255, so ration must see the signal to preserve exit 130.
    let guard = sys::ForegroundSignalGuard::install_for_shared_pgrp();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn ssh for '{host_name}': {e}"))?;
    guard.attach_shared_pgrp_pid(child.id());

    let relay = if let Some(prefix) = stdin_prefix
        && let Some(ssh_stdin) = child.stdin.take()
    {
        spawn_stdin_relay(ssh_stdin, prefix.to_vec())
    } else {
        None
    };

    let status = child
        .wait()
        .map_err(|e| format!("ssh wait failed for '{host_name}': {e}"));
    // Clear the reaped ssh PID before joining the stdin relay so a late signal cannot hit a reused PID.
    guard.clear_shared_pgrp_pid();
    if let Some((stop_wr, handle)) = relay {
        drop(stop_wr);
        let _ = handle.join();
    }
    drop(guard);

    let status = status?;
    if let Some(sig) = sys::ForegroundSignalGuard::received_signal() {
        return Ok(128 + sig);
    }
    Ok(runner::status_to_code(status))
}

fn is_disconnect_io(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof
    )
}

fn write_request(stream: &mut UnixStream, req: &Request) -> Result<(), WireError> {
    let mut json = serde_json::to_string(req)
        .map_err(|e| WireError::Other(format!("failed to serialize request: {e}")))?;
    json.push('\n');
    stream
        .write_all(json.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| {
            let msg = format!("failed to send request to daemon: {e}");
            if is_disconnect_io(&e) {
                WireError::Disconnected(msg)
            } else if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                WireError::TimedOut(msg)
            } else {
                WireError::Other(msg)
            }
        })
}

fn read_response(reader: &mut BufReader<UnixStream>) -> Result<Response, WireError> {
    let mut line = String::new();
    let n = read_bounded_line(reader, &mut line, MAX_WIRE_LINE_BYTES).map_err(|e| {
        let msg = format!("failed to read daemon response: {e}");
        if is_disconnect_io(&e) {
            WireError::Disconnected(msg)
        } else if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
            WireError::TimedOut(msg)
        } else {
            WireError::Other(msg)
        }
    })?;
    if n == 0 {
        return Err(WireError::Disconnected(
            "daemon closed connection unexpectedly".to_string(),
        ));
    }
    serde_json::from_str(line.trim()).map_err(|e| {
        WireError::Other(format!(
            "invalid daemon response JSON: {e} (raw: {})",
            line.trim()
        ))
    })
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Client-side affinity guard: never widen a foreground job beyond `caller_ceiling`.
/// Fails closed when a non-empty grant is disjoint from `caller_ceiling`.
#[cfg(any(target_os = "linux", test))]
fn constrain_assigned_cpus_for_caller(
    assigned: Vec<u32>,
    caller_ceiling: &[u32],
) -> Result<Vec<u32>, String> {
    if assigned.is_empty() || caller_ceiling.is_empty() {
        return Ok(assigned);
    }
    let ceiling_set: std::collections::BTreeSet<u32> = caller_ceiling.iter().copied().collect();
    if assigned.iter().all(|c| ceiling_set.contains(c)) {
        return Ok(assigned);
    }
    let inter: Vec<u32> = assigned
        .into_iter()
        .filter(|c| ceiling_set.contains(c))
        .collect();
    if !inter.is_empty() {
        Ok(inter)
    } else {
        Err(format!(
            "granted CPUs do not overlap caller CPU affinity (allowed: {})",
            crate::cpuset::format_cpulist(caller_ceiling)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_run_payload_framing_handles_large_and_hostile_data() {
        let mut set_env = BTreeMap::new();
        set_env.insert("SECRET".into(), "s'\"\\$!`\nval".into());
        let payload = RunOptions {
            mode: Mode::Exclusive { cpus: None },
            priority: 5,
            label: "it's!a\\b".into(),
            cwd: Some("~/work".into()),
            argv: vec![
                "/bin/echo".into(),
                "x!\\'\n$`".repeat(30_000), // >210 KiB, far above Linux's 128 KiB MAX_ARG_STRLEN
            ],
            shell: None,
            env_caps: true,
            mem_mb: 1024,
            locks: vec!["gpu0".into()],
            after: vec![1],
            after_any: vec![2],
            time_limit_secs: Some(60),
            max_wait_secs: Some(30),
            quiet: true,
            set_env,
        };
        let framed = encode_remote_run_payload(&payload).unwrap();
        let nl = framed.iter().position(|&b| b == b'\n').unwrap();
        let len: usize = std::str::from_utf8(&framed[..nl]).unwrap().parse().unwrap();
        assert_eq!(len, framed.len() - nl - 1);
        let decoded: RunOptions = serde_json::from_slice(&framed[nl + 1..]).unwrap();
        assert_eq!(decoded.argv, payload.argv);
        assert_eq!(decoded.set_env, payload.set_env);
        assert_eq!(decoded.label, payload.label);
    }

    #[test]
    fn remote_posix_cmd_keeps_homebrew_out_of_exported_path_and_handles_empty_path() {
        let cmd_str = build_remote_posix_cmd(
            "/bin/sh",
            &["-c".to_string(), "printf '%s' \"$PATH\"".to_string()],
            None,
            false,
        );

        let out_nonempty = Command::new("/bin/sh")
            .args(["-c", &cmd_str])
            .env("HOME", "/tmp/home")
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(out_nonempty.status.success());
        assert_eq!(
            String::from_utf8(out_nonempty.stdout).unwrap(),
            "/tmp/home/.local/bin:/tmp/home/.cargo/bin:/usr/bin:/bin"
        );

        let out_empty = Command::new("/bin/sh")
            .args(["-c", &cmd_str])
            .env("HOME", "/tmp/home")
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(out_empty.status.success());
        let empty_path = String::from_utf8(out_empty.stdout).unwrap();
        assert_eq!(empty_path, "/tmp/home/.local/bin:/tmp/home/.cargo/bin");
        assert!(!empty_path.contains("::"));
        assert!(!empty_path.ends_with(':'));

        // Bare `ration` finds an executable in Homebrew fallback dirs without exporting them into PATH.
        let fake_brew =
            std::env::temp_dir().join(format!("rationd-brew-bin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&fake_brew);
        fs::create_dir_all(&fake_brew).unwrap();
        let stub = fake_brew.join("ration");
        fs::write(
            &stub,
            "#!/bin/sh\nprintf 'ARG=%s\\nPATH=%s\\n' \"$1\" \"$PATH\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let bare_cmd = build_remote_posix_cmd("ration", &["_rpc".to_string()], None, false);
        let rewritten = bare_cmd.replacen("/opt/homebrew/bin", &fake_brew.display().to_string(), 1);
        assert_ne!(rewritten, bare_cmd);
        let out_brew = Command::new("/bin/sh")
            .args(["-c", &rewritten])
            .env("HOME", "/tmp/home-no-ration")
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&fake_brew);
        assert!(
            out_brew.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out_brew.stderr)
        );
        assert_eq!(
            String::from_utf8(out_brew.stdout).unwrap(),
            "ARG=_rpc\nPATH=/tmp/home-no-ration/.local/bin:/tmp/home-no-ration/.cargo/bin:/usr/bin:/bin\n"
        );
    }

    #[test]
    fn remote_missing_binary_hint_points_to_install_docs_and_ration_bin() {
        let msg = format_ssh_failure("devbox", "devbox", None, "sh: ration: not found");
        assert!(msg.contains("https://github.com/jzluo/rationd#install"));
        assert!(msg.contains("ration_bin"));
    }

    #[test]
    fn deliberate_taskset_mask_is_preserved_against_wider_daemon_grant() {
        let caller_taskset = vec![4, 5, 6, 7];

        // Disjoint non-empty grant fails closed.
        let err = constrain_assigned_cpus_for_caller(vec![14, 15], &caller_taskset).unwrap_err();
        assert!(err.contains("do not overlap caller CPU affinity"), "{err}");
        // Empty grant stays empty.
        assert_eq!(
            constrain_assigned_cpus_for_caller(Vec::new(), &caller_taskset).unwrap(),
            Vec::<u32>::new()
        );
        // Subset grant inside ceiling is honored directly.
        assert_eq!(
            constrain_assigned_cpus_for_caller(vec![5, 6], &caller_taskset).unwrap(),
            vec![5, 6]
        );
        // Wider pool grant narrows to the intersection with the caller's mask.
        assert_eq!(
            constrain_assigned_cpus_for_caller((0..16).collect(), &caller_taskset).unwrap(),
            caller_taskset
        );
        // Full-host ceiling preserves daemon grant.
        let host_eff: Vec<u32> = (0..16).collect();
        assert_eq!(
            constrain_assigned_cpus_for_caller(vec![14, 15], &host_eff).unwrap(),
            vec![14, 15]
        );
    }
}
