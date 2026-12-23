use crate::config::{self, EffectiveConfig};
use crate::load;
use crate::protocol::{
    JobId, JobOrigin, JobState, JobSummary, LogStream, MAX_WIRE_LINE_BYTES, Mode, Request,
    Response, read_bounded_line,
};
use crate::runner::{self, SpawnSpec};
use crate::scheduler::{
    EnqueueSpec, GrantEvent, KillTarget, MAX_HISTORY, ManagedGrant, Scheduler, SchedulerConfig,
    SideEffects,
};
use crate::sys::{self, FileId, FileLock, JobTarget};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

struct CounterGuard<'a> {
    counter: &'a AtomicUsize,
}

impl<'a> CounterGuard<'a> {
    fn increment(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self { counter }
    }
}

impl Drop for CounterGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ConnectionGuard(Arc<DaemonState>);

impl ConnectionGuard {
    fn new(state: Arc<DaemonState>) -> Self {
        state.active_connections.fetch_add(1, Ordering::SeqCst);
        Self(state)
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ManagedWorkerGuard(Arc<DaemonState>);

impl ManagedWorkerGuard {
    fn new(state: Arc<DaemonState>) -> Self {
        state.active_managed_workers.fetch_add(1, Ordering::SeqCst);
        Self(state)
    }
}

impl Drop for ManagedWorkerGuard {
    fn drop(&mut self) {
        // Lock scheduler briefly so shutdown waiting on `job_done_cv` cannot miss the transition to 0.
        let _sched = self.0.scheduler.lock().unwrap();
        self.0.active_managed_workers.fetch_sub(1, Ordering::SeqCst);
        self.0.job_done_cv.notify_all();
    }
}

struct TeardownGuard {
    state: Arc<DaemonState>,
    job_id: JobId,
}

impl Drop for TeardownGuard {
    fn drop(&mut self) {
        let mut sched = self.state.scheduler.lock().unwrap();
        sched.report_teardown_done(self.job_id);
        self.state.job_done_cv.notify_all();
    }
}

fn summary_rank(state: JobState) -> u8 {
    match state {
        JobState::Queued => 0,
        JobState::Running => 1,
        JobState::Completed | JobState::Failed | JobState::Cancelled => 2,
    }
}

fn format_shutdown_message(cancelled_submitted: usize, running_foreground: usize) -> String {
    let mut parts = Vec::new();
    if cancelled_submitted > 0 {
        let noun = if cancelled_submitted == 1 {
            "job"
        } else {
            "jobs"
        };
        parts.push(format!("cancelled {cancelled_submitted} submitted {noun}"));
    }
    if running_foreground > 0 {
        let phrase = if running_foreground == 1 {
            "1 foreground job continues untracked".to_string()
        } else {
            format!("{running_foreground} foreground jobs continue untracked")
        };
        parts.push(phrase);
    }
    if parts.is_empty() {
        "daemon shutting down".to_string()
    } else {
        format!("daemon shutting down ({})", parts.join("; "))
    }
}

struct WakeupPipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}

impl WakeupPipe {
    fn new() -> io::Result<Self> {
        let (read_fd, write_fd) = sys::create_pipe(true, true)?;
        Ok(Self { read_fd, write_fd })
    }

    fn wake(&self) {
        let byte: u8 = 1;
        unsafe {
            libc::write(
                self.write_fd.as_raw_fd(),
                (&byte as *const u8).cast::<libc::c_void>(),
                1,
            );
        }
    }

    fn read_raw_fd(&self) -> libc::c_int {
        self.read_fd.as_raw_fd()
    }
}

struct ManagedExecSpec {
    mode: Mode,
    mem_mb: u64,
    cwd: String,
    argv: Vec<String>,
    shell: Option<String>,
    env_caps: bool,
    env: Option<BTreeMap<String, String>>,
    set_env: BTreeMap<String, String>,
}

struct DaemonState {
    scheduler: Mutex<Scheduler>,
    cpu_pool_ids: Vec<u32>,
    cpu_quota_default: bool,
    lease_cancel_streams: Mutex<BTreeMap<JobId, UnixStream>>,
    pending_managed: Mutex<BTreeMap<JobId, ManagedExecSpec>>,
    job_done_cv: Condvar,
    active_connections: AtomicUsize,
    active_waiters: AtomicUsize,
    active_managed_workers: AtomicUsize,
    shutdown: AtomicBool,
    skip_disk_writes: AtomicBool,
    shutdown_acks_pending: AtomicUsize,
    wakeup: WakeupPipe,
    shutdown_done: (Mutex<Option<String>>, Condvar),
    host_total_cpus: u32,
    logs_dir: PathBuf,
    next_id_path: PathBuf,
    persisted_next_id: Mutex<JobId>,
    summary_write_lock: Mutex<()>,
    budget_write_lock: Mutex<()>,
    config_path: PathBuf,
    lock_path: PathBuf,
    socket_path: PathBuf,
    admin_token: Option<String>,
    admin_token_path: PathBuf,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

impl DaemonState {
    fn check_admin_auth(&self, provided: Option<&str>) -> Result<(), String> {
        let Some(expected) = self.admin_token.as_deref() else {
            return Ok(());
        };
        if provided.is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected.as_bytes())) {
            Ok(())
        } else {
            Err("permission denied: daemon is in lease-only mode (admin token required; run from an unsandboxed shell with access to the state directory)".to_string())
        }
    }

    fn log_paths(&self, job_id: JobId) -> (PathBuf, PathBuf) {
        (
            self.logs_dir.join(format!("job-{job_id}.out")),
            self.logs_dir.join(format!("job-{job_id}.err")),
        )
    }

    fn summary_path(&self, job_id: JobId) -> PathBuf {
        self.logs_dir.join(format!("job-{job_id}.json"))
    }

    // Hold the lock across the write so concurrent enqueues can't persist an older counter last.
    fn persist_next_id(&self, next_id: JobId) {
        if self.skip_disk_writes.load(Ordering::SeqCst) {
            return;
        }
        let mut persisted = self.persisted_next_id.lock().unwrap();
        if next_id > *persisted {
            match write_private_atomic(&self.next_id_path, next_id.to_string().as_bytes()) {
                Ok(()) => *persisted = next_id,
                Err(e) => eprintln!(
                    "[ration] warning: failed to persist {}: {e}",
                    self.next_id_path.display()
                ),
            }
        }
    }

    // Serialize summary writes and skip stale states so a slower enqueue/start cannot clobber a terminal summary.
    fn persist_summary(&self, summary: &JobSummary) {
        if self.skip_disk_writes.load(Ordering::SeqCst) {
            return;
        }
        let _guard = self.summary_write_lock.lock().unwrap();
        let current = self.scheduler.lock().unwrap().find_job(summary.id);
        if !current.is_some_and(|cur| summary_rank(cur.state) <= summary_rank(summary.state)) {
            return;
        }
        if let Ok(bytes) = serde_json::to_vec(summary) {
            let path = self.summary_path(summary.id);
            if let Err(e) = write_private_atomic(&path, &bytes) {
                eprintln!(
                    "[ration] warning: failed to persist {}: {e}",
                    path.display()
                );
            }
        }
    }

    fn remove_evicted_logs(&self, job_ids: &[JobId]) {
        if job_ids.is_empty() || self.skip_disk_writes.load(Ordering::SeqCst) {
            return;
        }
        let _guard = self.summary_write_lock.lock().unwrap();
        for &job_id in job_ids {
            let (out_p, err_p) = self.log_paths(job_id);
            let _ = fs::remove_file(out_p);
            let _ = fs::remove_file(err_p);
            let _ = fs::remove_file(self.summary_path(job_id));
        }
    }

    fn is_managed_job_startable(&self, sched: &Scheduler, job_id: JobId) -> bool {
        !self.shutdown.load(Ordering::SeqCst)
            && !sys::shutdown_signal_received()
            && !sched.is_shutting_down()
            && sched.is_running_active(job_id)
    }

    fn spawn_managed_worker(self: &Arc<Self>, grant: ManagedGrant) {
        let Some(exec) = self.pending_managed.lock().unwrap().remove(&grant.job_id) else {
            return;
        };
        let worker_guard = ManagedWorkerGuard::new(Arc::clone(self));
        let st_worker = Arc::clone(self);
        let job_id = grant.job_id;
        let spawned = thread::Builder::new()
            .name(format!("ration-job-{job_id}"))
            .spawn(move || {
                let _worker_guard = worker_guard;
                let startable = {
                    let sched = st_worker.scheduler.lock().unwrap();
                    st_worker.is_managed_job_startable(&sched, job_id)
                };
                if !startable {
                    st_worker.finish_and_notify(job_id, None, Some("cancelled before start"));
                    return;
                }

                let mut preamble = String::new();
                if exec.mode.is_exclusive() {
                    let sampled = load::sample_host_load(&st_worker.cpu_pool_ids);
                    let startable = {
                        let sched = st_worker.scheduler.lock().unwrap();
                        st_worker.is_managed_job_startable(&sched, job_id)
                    };
                    if !startable {
                        st_worker.finish_and_notify(job_id, None, Some("cancelled before start"));
                        return;
                    }
                    if let Some(w) = sampled.as_ref().and_then(load::external_busy_warning) {
                        preamble.push_str(&format!("[ration] warning: {w}\n"));
                    }
                }

                let (out_path, err_path) = st_worker.log_paths(job_id);
                let cwd_path = if exec.cwd.is_empty() {
                    None
                } else {
                    Some(Path::new(exec.cwd.as_str()))
                };
                // If a raw wire `Submit` omitted `env`, build a clean daemon environment without
                // inherited outer job thread caps or daemon-local `RATION_CPU_QUOTA`.
                let fallback_env = exec.env.is_none().then(|| {
                    let mut env = runner::collect_process_env();
                    for &var in runner::THREAD_ENV_VARS {
                        env.remove(var);
                    }
                    env.remove("RATION_CPU_QUOTA");
                    env
                });
                let cpu_quota_cpus = runner::compute_cpu_quota_cpus(
                    grant.effective_cpus,
                    st_worker.host_total_cpus,
                    &grant.assigned_cpus,
                    &[],
                );
                let effective_env = exec.env.as_ref().or(fallback_env.as_ref());
                let spawn_spec = SpawnSpec {
                    job_id: Some(job_id),
                    daemon_socket: Some(&st_worker.socket_path),
                    mode: exec.mode,
                    effective_cpus: grant.effective_cpus,
                    explicit_cpu_cap: grant.explicit_cpu_cap,
                    host_total_cpus: st_worker.host_total_cpus,
                    assigned_cpus: &grant.assigned_cpus,
                    cpu_quota_cpus,
                    cpu_quota_default: st_worker.cpu_quota_default,
                    mem_mb: exec.mem_mb,
                    qos: grant.qos,
                    env_caps: exec.env_caps,
                    cwd: cwd_path,
                    argv: &exec.argv,
                    shell: exec.shell.as_deref(),
                    env: effective_env,
                    set_env: &exec.set_env,
                };
                // Prepare the command (including systemd quota preflight) before the final cancel
                // check and log creation so a cancel arriving during preflight aborts cleanly.
                let prepared = runner::prepare_managed(&spawn_spec);
                let still_startable = {
                    let sched = st_worker.scheduler.lock().unwrap();
                    st_worker.is_managed_job_startable(&sched, job_id)
                };
                if !still_startable {
                    st_worker.finish_and_notify(job_id, None, Some("cancelled before start"));
                    return;
                }
                match prepared.and_then(|p| {
                    if let Some(w) = p.warning() {
                        preamble.push_str(&format!("[ration] warning: {w}\n"));
                    }
                    let stderr_preamble = (!preamble.is_empty()).then_some(preamble.as_str());
                    runner::spawn_prepared_managed(p, &out_path, &err_path, stderr_preamble)
                }) {
                    Ok(runner::SpawnedManaged {
                        mut child,
                        systemd_scope_unit,
                    }) => {
                        let pid = child.id();
                        let start_time = sys::process_start_time(pid);
                        let reg_effects = st_worker.scheduler.lock().unwrap().register_child_pgid(
                            job_id,
                            pid,
                            start_time,
                            Some(pid),
                        );
                        st_worker.job_done_cv.notify_all();
                        st_worker.apply_deferred_effects(reg_effects);
                        // Wait without reaping (`WNOWAIT`) so the root zombie keeps its PID, PGID,
                        // and SID pinned while teardown runs. On Linux without `/proc`
                        // (`start_time.is_none()`), skip holding the zombie across teardown because
                        // `kill(-pgid, 0)` still reports 0 for an unreaped zombie; `finish_and_notify`
                        // still holds slots/locks until teardown completes.
                        let skip_nowait = cfg!(target_os = "linux") && start_time.is_none();
                        let nowait_err = if skip_nowait {
                            None
                        } else {
                            match sys::wait_child_exit_nowait(pid) {
                                Ok(()) => {
                                    let mut sched = st_worker.scheduler.lock().unwrap();
                                    sched.report_managed_root_exited(job_id);
                                    while sched.is_teardown_in_progress(job_id) {
                                        sched = st_worker.job_done_cv.wait(sched).unwrap();
                                    }
                                    None
                                }
                                Err(e) => Some(e),
                            }
                        };
                        let (code, stop_scope) = match child.wait() {
                            Ok(status) => {
                                let was_signaled = status.signal().is_some();
                                let was_cancelled = st_worker
                                    .scheduler
                                    .lock()
                                    .unwrap()
                                    .cancel_reason_for_running(job_id)
                                    .is_some();
                                (
                                    runner::status_to_code(status),
                                    was_signaled || was_cancelled,
                                )
                            }
                            Err(e) => {
                                let detail = nowait_err.unwrap_or(e);
                                if let Ok(mut f) = sys::create_private_file(&err_path, true) {
                                    let _ = writeln!(f, "[ration] wait failed: {detail}");
                                }
                                (1, true)
                            }
                        };
                        if let Some(unit) = systemd_scope_unit.as_deref() {
                            sys::finish_systemd_scope_best_effort(
                                unit,
                                stop_scope,
                                effective_env,
                                &exec.set_env,
                            );
                        }
                        if skip_nowait {
                            st_worker
                                .scheduler
                                .lock()
                                .unwrap()
                                .report_managed_root_exited(job_id);
                        }
                        st_worker.finish_and_notify(job_id, Some(code), None);
                    }
                    Err(e) => {
                        if let Ok(mut f) = sys::create_private_file(&err_path, true) {
                            let _ = writeln!(
                                f,
                                "[ration] error: {}",
                                runner::format_spawn_error(
                                    exec.argv.first().map(String::as_str),
                                    exec.shell.is_some(),
                                    &e,
                                )
                            );
                        }
                        st_worker.finish_and_notify(job_id, Some(127), None);
                    }
                }
            });
        if let Err(e) = spawned {
            let (_, err_path) = self.log_paths(job_id);
            if let Ok(mut f) = sys::create_private_file(&err_path, true) {
                let _ = writeln!(f, "[ration] failed to spawn worker thread: {e}");
            }
            self.finish_and_notify(job_id, Some(127), None);
        }
    }

    fn run_teardown_sync(self: &Arc<Self>, target: KillTarget, grace: Duration) {
        let _guard = TeardownGuard {
            state: Arc::clone(self),
            job_id: target.job_id,
        };
        sys::kill_job_graceful(target.target, grace, Some(&self.shutdown), target.wake_pid);
    }

    fn spawn_teardown(self: &Arc<Self>, target: KillTarget, grace: Duration) {
        let st_kill = Arc::clone(self);
        if thread::Builder::new()
            .name(format!("ration-kill-{}", target.job_id))
            .spawn(move || st_kill.run_teardown_sync(target, grace))
            .is_err()
        {
            self.run_teardown_sync(target, grace);
        }
    }

    /// Execute deferred side effects outside the scheduler mutex.
    fn apply_deferred_effects(self: &Arc<Self>, effects: SideEffects) {
        if let Some(next_id) = effects.next_id {
            self.persist_next_id(next_id);
        }
        for summary in &effects.persist_summaries {
            self.persist_summary(summary);
        }
        let kill_grace = if self.shutdown.load(Ordering::SeqCst) {
            Duration::from_millis(1500)
        } else {
            Duration::from_secs(3)
        };
        for (job_id, reason) in effects.cancel_lease_ids {
            let mut stream = self.lease_cancel_streams.lock().unwrap().remove(&job_id);
            let sent = stream.as_mut().is_some_and(|s| {
                write_response(
                    s,
                    &Response::Cancelled {
                        job_id,
                        reason: reason.clone(),
                    },
                )
                .is_ok()
            });
            if !sent {
                let target = self
                    .scheduler
                    .lock()
                    .unwrap()
                    .begin_disconnect_teardown(job_id, &reason);
                if let Some(target) = target {
                    self.spawn_teardown(target, kill_grace);
                }
            }
        }
        if !effects.cancelled_managed_ids.is_empty() {
            let mut pending = self.pending_managed.lock().unwrap();
            for job_id in effects.cancelled_managed_ids {
                pending.remove(&job_id);
            }
        }
        for target in effects.kill_targets {
            self.spawn_teardown(target, kill_grace);
        }
        for (pid, start_time) in effects.wake_pids {
            sys::signal_verified_pid(pid, start_time, libc::SIGCONT);
        }
        let mut dead_grants = Vec::new();
        for n in effects.notifications {
            let is_grant = matches!(n.event, GrantEvent::Granted { .. });
            if n.tx.send(n.event).is_err() && is_grant {
                dead_grants.push(n.job_id);
            }
        }
        for grant in effects.managed_grants {
            self.spawn_managed_worker(grant);
        }
        self.remove_evicted_logs(&effects.evicted_log_ids);
        for job_id in dead_grants {
            self.finish_and_notify(job_id, None, Some("client disconnected"));
        }
    }

    fn shutdown_managed_jobs(self: &Arc<Self>) -> String {
        self.shutdown.store(true, Ordering::SeqCst);
        let plan = self.scheduler.lock().unwrap().begin_shutdown();

        self.apply_deferred_effects(plan.effects);
        self.job_done_cv.notify_all();

        // Wait until managed workers and any active teardowns finish before exiting.
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut sched = self.scheduler.lock().unwrap();
        while self.active_managed_workers.load(Ordering::SeqCst) > 0 || sched.has_active_teardowns()
        {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (guard, _) = self.job_done_cv.wait_timeout(sched, rem).unwrap();
            sched = guard;
        }
        drop(sched);

        format_shutdown_message(plan.cancelled_submitted, plan.running_foreground)
    }

    fn finish_and_notify(
        self: &Arc<Self>,
        job_id: JobId,
        exit_code: Option<i32>,
        cancel_reason: Option<&str>,
    ) -> Option<String> {
        let (changed, reason, effects) = {
            let mut sched = self.scheduler.lock().unwrap();
            while sched.is_teardown_in_progress(job_id) {
                sched = self.job_done_cv.wait(sched).unwrap();
            }
            sched.finish(job_id, exit_code, cancel_reason)
        };
        self.lease_cancel_streams.lock().unwrap().remove(&job_id);
        self.apply_deferred_effects(effects);
        if changed {
            self.job_done_cv.notify_all();
        }
        reason
    }
}

fn live_lock_path(lock_path: &Path) -> PathBuf {
    lock_path.with_file_name("live.lock")
}

fn with_state_dir_hint(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::PermissionDenied {
        io::Error::new(
            e.kind(),
            format!("{e}; set RATION_STATE_DIR to a directory you own"),
        )
    } else {
        e
    }
}

fn ensure_daemon_dirs(
    socket_path: &Path,
    owns_socket_dir: bool,
    next_id_path: &Path,
    logs_dir: &Path,
) -> io::Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let ensure = if owns_socket_dir {
            sys::ensure_private_dir(parent)
        } else {
            sys::ensure_owned_dir(parent)
        };
        ensure.map_err(with_state_dir_hint)?;
    }
    if let Some(parent) = next_id_path.parent()
        && !parent.as_os_str().is_empty()
    {
        sys::ensure_private_dir(parent)?;
    }
    sys::ensure_private_dir(logs_dir)?;
    Ok(())
}

fn unlink_own_socket(socket_path: &Path, socket_id: FileId) {
    if sys::file_id(socket_path).ok() == Some(socket_id) {
        let _ = fs::remove_file(socket_path);
    }
}

enum SocketStatus {
    Intact,
    Restored,
    LostOwnership,
}

fn check_socket_and_lock(
    state: &DaemonState,
    owns_socket_dir: bool,
    live_lock_path: &Path,
    live_lock: &mut FileLock,
    live_lock_id: &mut FileId,
    listener: &mut UnixListener,
    socket_id: &mut FileId,
) -> SocketStatus {
    match sys::file_id(&state.socket_path) {
        Ok(id) if id == *socket_id => {
            if sys::file_id(live_lock_path).ok() == Some(*live_lock_id) {
                return SocketStatus::Intact;
            }
        }
        Ok(_) => return SocketStatus::LostOwnership,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return SocketStatus::LostOwnership,
    }

    let Ok(_lock) = FileLock::lock_exclusive(&state.lock_path) else {
        return SocketStatus::LostOwnership;
    };

    if sys::file_id(live_lock_path).ok() != Some(*live_lock_id) {
        match FileLock::try_lock_exclusive(live_lock_path) {
            Ok(Some(new_lock)) => {
                let Ok(new_id) = new_lock.file_id() else {
                    return SocketStatus::LostOwnership;
                };
                *live_lock = new_lock;
                *live_lock_id = new_id;
            }
            Ok(None) | Err(_) => return SocketStatus::LostOwnership,
        }
    }

    if ensure_daemon_dirs(
        &state.socket_path,
        owns_socket_dir,
        &state.next_id_path,
        &state.logs_dir,
    )
    .is_err()
    {
        return SocketStatus::LostOwnership;
    }

    if !state.next_id_path.exists() {
        *state.persisted_next_id.lock().unwrap() = 0;
    }

    match sys::file_id(&state.socket_path) {
        Ok(id) if id == *socket_id => SocketStatus::Intact,
        Ok(_) => SocketStatus::LostOwnership,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let Ok(new_listener) = UnixListener::bind(&state.socket_path) else {
                return SocketStatus::LostOwnership;
            };
            sys::chmod_private_file(&state.socket_path);
            if new_listener.set_nonblocking(true).is_err() {
                let _ = fs::remove_file(&state.socket_path);
                return SocketStatus::LostOwnership;
            }
            let Ok(new_sock_id) = sys::file_id(&state.socket_path) else {
                let _ = fs::remove_file(&state.socket_path);
                return SocketStatus::LostOwnership;
            };
            *listener = new_listener;
            *socket_id = new_sock_id;
            SocketStatus::Restored
        }
        Err(_) => SocketStatus::LostOwnership,
    }
}

fn already_running_error(socket_path: &Path) -> io::Error {
    let detail = (|| -> Option<String> {
        let mut stream = UnixStream::connect(socket_path).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let mut req = serde_json::to_string(&Request::Ping {}).ok()?;
        req.push('\n');
        stream.write_all(req.as_bytes()).ok()?;
        stream.flush().ok()?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = read_bounded_line(&mut reader, &mut line, MAX_WIRE_LINE_BYTES).ok()?;
        if n == 0 {
            return None;
        }
        match serde_json::from_str::<Response>(line.trim()).ok()? {
            Response::Pong {
                pid, allow_submit, ..
            } => {
                let mode = if allow_submit {
                    "allow_submit=true"
                } else {
                    "lease-only"
                };
                Some(format!(
                    "ration daemon is already running (pid={pid}, {mode}, socket={}); run `ration daemon stop` first",
                    socket_path.display()
                ))
            }
            _ => None,
        }
    })()
    .unwrap_or_else(|| {
        format!(
            "ration daemon is already running (socket={}); run `ration daemon stop` first",
            socket_path.display()
        )
    });
    io::Error::new(io::ErrorKind::AlreadyExists, detail)
}

pub fn run_daemon(
    cfg: EffectiveConfig,
    spawned_under_lock: bool,
    disable_auto_exit: bool,
) -> io::Result<()> {
    if !cfg.config_errors.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "refusing to start daemon with invalid configuration: {}",
                cfg.config_errors.join("; ")
            ),
        ));
    }
    sys::check_socket_path_len(&cfg.socket_path).map_err(io::Error::other)?;
    let live_lock_path = live_lock_path(&cfg.lock_path);

    let (mut live_lock, mut live_lock_id, mut listener, mut socket_id) = {
        let _lock = if spawned_under_lock {
            None
        } else {
            Some(FileLock::lock_exclusive(&cfg.lock_path).map_err(with_state_dir_hint)?)
        };
        let Some(live_lock) =
            FileLock::try_lock_exclusive(&live_lock_path).map_err(with_state_dir_hint)?
        else {
            if spawned_under_lock {
                return Ok(());
            }
            return Err(already_running_error(&cfg.socket_path));
        };
        let live_lock_id = live_lock.file_id()?;
        ensure_daemon_dirs(
            &cfg.socket_path,
            cfg.owns_socket_dir,
            &cfg.next_id_path,
            &cfg.logs_dir,
        )?;
        if let Ok(meta) = fs::symlink_metadata(&cfg.socket_path) {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            if !meta.file_type().is_socket() || meta.uid() != sys::current_euid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to replace non-owned or non-socket path {}",
                        cfg.socket_path.display()
                    ),
                ));
            }
            if UnixStream::connect(&cfg.socket_path).is_ok() {
                if spawned_under_lock {
                    return Ok(());
                }
                return Err(already_running_error(&cfg.socket_path));
            }
            let _ = fs::remove_file(&cfg.socket_path);
        }
        let listener = UnixListener::bind(&cfg.socket_path)?;
        sys::chmod_private_file(&cfg.socket_path);
        listener.set_nonblocking(true)?;
        let socket_id = sys::file_id(&cfg.socket_path)?;
        (live_lock, live_lock_id, listener, socket_id)
    };

    let admin_token = if !cfg.allow_submit {
        let tok = sys::generate_random_hex_token()?;
        write_private_atomic(&cfg.admin_token_path, tok.as_bytes())?;
        Some(tok)
    } else {
        let _ = fs::remove_file(&cfg.admin_token_path);
        None
    };

    // Track the stable executable path and identity so upgrades are detected both on Linux (where
    // `/proc/self/exe` becomes "(deleted)") and on Homebrew (where `opt/<formula>` repoints to the
    // new Cellar version even when the old Cellar directory is still on disk).
    let exe_identity = std::env::current_exe()
        .and_then(fs::canonicalize)
        .ok()
        .map(|canon| sys::stable_exe_path(&canon))
        .and_then(|path| sys::exe_id(&path).ok().map(|id| (path, id)));

    sys::install_shutdown_signal_handlers();

    let wakeup = WakeupPipe::new()?;
    let next_id_path = cfg.next_id_path.clone();
    let (initial_recent, max_log_id) = load_and_prune_history(&cfg.logs_dir);
    // Keep job IDs monotonic even if `next_id` is missing or lags behind persisted log files.
    let initial_next_id = fs::read_to_string(&next_id_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(1)
        .max(max_log_id + 1);
    let mut scheduler = Scheduler::new(SchedulerConfig {
        initial_next_id,
        max_cpus: cfg.max_cpus,
        env_max_cpus: cfg.env_max_cpus,
        default_cpus: cfg.default_cpus,
        max_mem_mb: cfg.max_mem_mb,
        env_max_mem_mb: cfg.env_max_mem_mb,
        cpu_pool: cfg.cpu_pool_ids.clone(),
        shared_qos: cfg.shared_qos,
        hardware: cfg.hardware.clone(),
        hostname: sys::hostname(),
        idle_secs: cfg.idle_secs,
        allow_submit: cfg.allow_submit,
        disable_auto_exit,
    });
    scheduler.restore_recent(initial_recent);
    let state = Arc::new(DaemonState {
        scheduler: Mutex::new(scheduler),
        cpu_pool_ids: cfg.cpu_pool_ids.clone(),
        cpu_quota_default: cfg.cpu_quota_file,
        lease_cancel_streams: Mutex::new(BTreeMap::new()),
        pending_managed: Mutex::new(BTreeMap::new()),
        job_done_cv: Condvar::new(),
        active_connections: AtomicUsize::new(0),
        active_waiters: AtomicUsize::new(0),
        active_managed_workers: AtomicUsize::new(0),
        shutdown: AtomicBool::new(false),
        skip_disk_writes: AtomicBool::new(false),
        shutdown_acks_pending: AtomicUsize::new(0),
        wakeup,
        shutdown_done: (Mutex::new(None), Condvar::new()),
        host_total_cpus: cfg.hardware.total_cpus,
        logs_dir: cfg.logs_dir.clone(),
        next_id_path,
        persisted_next_id: Mutex::new(0),
        summary_write_lock: Mutex::new(()),
        budget_write_lock: Mutex::new(()),
        config_path: cfg.config_path.clone(),
        lock_path: cfg.lock_path.clone(),
        socket_path: cfg.socket_path.clone(),
        admin_token,
        admin_token_path: cfg.admin_token_path.clone(),
    });

    let wake_fd = state.wakeup.read_raw_fd();
    let mut last_periodic_check = Instant::now();

    loop {
        if state.shutdown.load(Ordering::SeqCst) || sys::shutdown_signal_received() {
            state.shutdown.store(true, Ordering::SeqCst);
            state.scheduler.lock().unwrap().mark_shutting_down();
            if sys::file_id(&live_lock_path).ok() != Some(live_lock_id) {
                state.skip_disk_writes.store(true, Ordering::SeqCst);
            }
            // Hold lock_path across socket unlink, managed-job teardown, and lifetime-lock
            // release so a restarted daemon sees persisted Cancelled summaries and can take
            // live.lock immediately after `daemon stop` returns.
            let message = {
                let _lock = if state.skip_disk_writes.load(Ordering::SeqCst) {
                    None
                } else {
                    FileLock::lock_exclusive(&state.lock_path).ok()
                };
                unlink_own_socket(&state.socket_path, socket_id);
                if !state.skip_disk_writes.load(Ordering::SeqCst) {
                    let _ = fs::remove_file(&state.admin_token_path);
                }
                drop(listener);
                let msg = state.shutdown_managed_jobs();
                drop(live_lock);
                msg
            };
            {
                let (lock, cv) = &state.shutdown_done;
                *lock.lock().unwrap() = Some(message);
                cv.notify_all();
            }
            // Wait briefly for any Shutdown handler waiting on `shutdown_done` to flush `Response::Ok`.
            let drain_deadline = Instant::now() + Duration::from_millis(250);
            while state.shutdown_acks_pending.load(Ordering::SeqCst) > 0
                && Instant::now() < drain_deadline
            {
                thread::sleep(Duration::from_millis(2));
            }
            break;
        }

        let mut pfds = [
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 250) };
        if state.shutdown.load(Ordering::SeqCst) || sys::shutdown_signal_received() {
            continue;
        }
        if rc > 0 && (pfds[0].revents & libc::POLLIN) != 0 {
            loop {
                if state.shutdown.load(Ordering::SeqCst) || sys::shutdown_signal_received() {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        spawn_connection_handler(&state, stream);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                        break;
                    }
                }
            }
        }

        let expired = state.scheduler.lock().unwrap().cancel_expired();
        if !expired.is_empty() {
            state.apply_deferred_effects(expired);
            state.job_done_cv.notify_all();
        }

        if last_periodic_check.elapsed() >= Duration::from_secs(1) {
            last_periodic_check = Instant::now();

            match check_socket_and_lock(
                &state,
                cfg.owns_socket_dir,
                &live_lock_path,
                &mut live_lock,
                &mut live_lock_id,
                &mut listener,
                &mut socket_id,
            ) {
                SocketStatus::Intact => {}
                SocketStatus::Restored => continue,
                SocketStatus::LostOwnership => {
                    state.shutdown.store(true, Ordering::SeqCst);
                    continue;
                }
            }

            let binary_replaced = exe_identity
                .as_ref()
                .is_some_and(|(path, id)| sys::exe_id(path).ok() != Some(*id));
            let is_idle = || {
                state.active_managed_workers.load(Ordering::SeqCst) == 0
                    && state.scheduler.lock().unwrap().is_idle_for_shutdown(
                        state.active_connections.load(Ordering::SeqCst),
                        state.active_waiters.load(Ordering::SeqCst),
                        binary_replaced,
                    )
            };
            if is_idle()
                && let Ok(_lock) = FileLock::lock_exclusive(&state.lock_path)
            {
                let mut got_conn = false;
                while let Ok((stream, _)) = listener.accept() {
                    got_conn = true;
                    spawn_connection_handler(&state, stream);
                }
                if !got_conn && is_idle() {
                    // Unlink the socket first while holding daemon.lock so no new clients can enter
                    // the listen backlog, then reply `Response::Retry` to any straggler already in
                    // the backlog so clients reconnect cleanly without retrying ambiguous disconnects.
                    unlink_own_socket(&state.socket_path, socket_id);
                    let _ = fs::remove_file(&state.admin_token_path);
                    while let Ok((mut stream, _)) = listener.accept() {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                        let _ = write_response(&mut stream, &Response::Retry);
                    }
                    drop(listener);
                    drop(live_lock);
                    break;
                }
            }
        }
    }

    Ok(())
}

fn spawn_connection_handler(state: &Arc<DaemonState>, stream: UnixStream) {
    let _ = stream.set_nonblocking(false);
    let guard = ConnectionGuard::new(Arc::clone(state));
    let st = Arc::clone(state);
    let _ = thread::Builder::new().spawn(move || {
        let _guard = guard;
        handle_connection(st, stream);
    });
}

fn handle_connection(state: Arc<DaemonState>, mut stream: UnixStream) {
    let expected_uid = sys::current_euid();
    match sys::peer_uid(&stream) {
        Ok(uid) if uid == expected_uid => {}
        Ok(other) => {
            let _ = write_response(
                &mut stream,
                &Response::Error {
                    message: format!("permission denied: peer uid {other} != {expected_uid}"),
                },
            );
            return;
        }
        Err(e) => {
            let _ = write_response(
                &mut stream,
                &Response::Error {
                    message: format!("peer authentication failed: {e}"),
                },
            );
            return;
        }
    }

    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    // Bound initial request wait so a wedged half-open client cannot pin active_connections forever.
    let _ = read_clone.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(read_clone);
    let mut line = String::new();
    match read_bounded_line(&mut reader, &mut line, MAX_WIRE_LINE_BYTES) {
        Ok(0) => return,
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            let _ = write_response(
                &mut stream,
                &Response::Error {
                    message: format!("invalid request: {e}"),
                },
            );
            return;
        }
        Err(_) => return,
    }
    let _ = reader.get_ref().set_read_timeout(None);

    let req: Request = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_response(
                &mut stream,
                &Response::Error {
                    message: format!(
                        "invalid request (daemon v{}): {e}; if you upgraded ration, run `ration daemon stop` to restart it",
                        env!("CARGO_PKG_VERSION")
                    ),
                },
            );
            return;
        }
    };

    match req {
        Request::Ping {} => {
            let allow_submit = state.scheduler.lock().unwrap().allow_submit();
            let _ = write_response(
                &mut stream,
                &Response::Pong {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    pid: std::process::id(),
                    allow_submit,
                },
            );
        }
        Request::Status {} => {
            let host_load = load::sample_host_load(&state.cpu_pool_ids);
            let mut snap = state.scheduler.lock().unwrap().snapshot(std::process::id());
            snap.host_load = host_load;
            let _ = write_response(&mut stream, &Response::Status(snap));
        }
        Request::Pause { admin_token } => {
            if let Err(message) = state.check_admin_auth(admin_token.as_deref()) {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
            let message = state.scheduler.lock().unwrap().pause();
            let _ = write_response(&mut stream, &Response::Ok { message });
        }
        Request::Resume { admin_token } => {
            if let Err(message) = state.check_admin_auth(admin_token.as_deref()) {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
            let (message, effects) = state.scheduler.lock().unwrap().resume();
            state.apply_deferred_effects(effects);
            let _ = write_response(&mut stream, &Response::Ok { message });
        }
        Request::SetBudget {
            max_cpus,
            max_mem_mb,
            reset,
            admin_token,
        } => {
            if let Err(message) = state.check_admin_auth(admin_token.as_deref()) {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
            if !reset && max_cpus.is_none() && max_mem_mb.is_none() {
                let message = state.scheduler.lock().unwrap().format_budget_summary();
                let _ = write_response(&mut stream, &Response::Ok { message });
                return;
            }
            let _budget_guard = state.budget_write_lock.lock().unwrap();
            let plan = {
                let sched = state.scheduler.lock().unwrap();
                match sched.plan_set_budget(max_cpus, max_mem_mb, reset) {
                    Ok(Some(plan)) => plan,
                    Ok(None) => unreachable!("read-only budget query handled above"),
                    Err(message) => {
                        drop(sched);
                        let _ = write_response(&mut stream, &Response::Error { message });
                        return;
                    }
                }
            };
            let prev_config = match config::persist_budget(
                &state.config_path,
                plan.persist_cpus,
                plan.persist_mem_mb,
                plan.reset,
            ) {
                Ok(prev) => prev,
                Err(message) => {
                    let _ = write_response(&mut stream, &Response::Error { message });
                    return;
                }
            };
            let res = state.scheduler.lock().unwrap().set_budget(
                plan.persist_cpus,
                plan.persist_mem_mb,
                plan.reset,
            );
            match res {
                Ok((message, effects)) => {
                    state.apply_deferred_effects(effects);
                    let _ = write_response(&mut stream, &Response::Ok { message });
                }
                Err(message) => {
                    config::restore_config_bytes(&state.config_path, prev_config);
                    let _ = write_response(&mut stream, &Response::Error { message });
                }
            }
        }
        Request::Clean { admin_token } => {
            if let Err(message) = state.check_admin_auth(admin_token.as_deref()) {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
            let (cleared_history, keep_ids, clean_next_id) =
                state.scheduler.lock().unwrap().clean_history();
            let mut removed_files = 0usize;
            {
                let _guard = state.summary_write_lock.lock().unwrap();
                if let Ok(entries) = fs::read_dir(&state.logs_dir) {
                    for entry in entries.flatten() {
                        if let Some(id) = parse_log_job_id(&entry.file_name())
                            && id < clean_next_id
                            && !keep_ids.contains(&id)
                            && fs::remove_file(entry.path()).is_ok()
                        {
                            removed_files += 1;
                        }
                    }
                }
            }
            let _ = write_response(
                &mut stream,
                &Response::Ok {
                    message: format!(
                        "cleaned {cleared_history} recent job(s) and {removed_files} log file(s)"
                    ),
                },
            );
        }
        Request::Shutdown { force, admin_token } => {
            if let Err(message) = state.check_admin_auth(admin_token.as_deref()) {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
            let reject_busy = {
                let mut sched = state.scheduler.lock().unwrap();
                if sched.is_busy() && !force {
                    true
                } else {
                    sched.mark_shutting_down();
                    false
                }
            };
            if reject_busy {
                let _ = write_response(
                    &mut stream,
                    &Response::Error {
                        message: "jobs are currently running or queued; pass --force to stop daemon anyway".to_string(),
                    },
                );
            } else {
                // Signal main loop to unlink the socket, stop submitted jobs, and persist
                // summaries before replying so `ration daemon stop && ration wait/status` never races.
                let _ack_guard = CounterGuard::increment(&state.shutdown_acks_pending);
                state.shutdown.store(true, Ordering::SeqCst);
                state.wakeup.wake();
                let (lock, cv) = &state.shutdown_done;
                let mut done = lock.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(6);
                while done.is_none() {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let (guard, _) = cv.wait_timeout(done, rem).unwrap();
                    done = guard;
                }
                let message = done
                    .clone()
                    .unwrap_or_else(|| "daemon shutting down".to_string());
                drop(done);
                let _ = write_response(&mut stream, &Response::Ok { message });
            }
        }
        Request::RegisterPid { .. } | Request::Release { .. } => {
            let _ = write_response(
                &mut stream,
                &Response::Error {
                    message: "register_pid and release are only valid on an active acquire lease"
                        .to_string(),
                },
            );
        }
        Request::Acquire {
            mode,
            priority,
            label,
            cwd,
            cmd,
            client_pid,
            mem_mb,
            locks,
            after,
            after_any,
            time_limit_secs,
        } => {
            handle_acquire(
                state,
                stream,
                reader,
                AcquireArgs {
                    mode,
                    priority,
                    label,
                    cwd,
                    cmd,
                    client_pid,
                    mem_mb,
                    locks,
                    after,
                    after_any,
                    time_limit_secs,
                },
            );
        }
        Request::Submit {
            mode,
            priority,
            label,
            cwd,
            argv,
            shell,
            env_caps,
            mem_mb,
            locks,
            after,
            after_any,
            time_limit_secs,
            env,
            set_env,
        } => {
            handle_submit(
                state,
                &mut stream,
                SubmitArgs {
                    mode,
                    priority,
                    label,
                    cwd,
                    argv,
                    shell,
                    env_caps,
                    mem_mb,
                    locks,
                    after,
                    after_any,
                    time_limit_secs,
                    env,
                    set_env,
                },
            );
        }
        Request::Wait {
            job_id,
            timeout_secs,
            waiter,
            admin_token,
        } => {
            let include_logs = state.check_admin_auth(admin_token.as_deref()).is_ok();
            handle_wait(
                state,
                &mut stream,
                job_id,
                timeout_secs,
                waiter,
                include_logs,
            );
        }
        Request::Logs {
            job_id,
            stream: which,
            tail_lines,
            max_bytes,
            offset_bytes,
            admin_token,
        } => {
            if let Err(message) = state.check_admin_auth(admin_token.as_deref()) {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
            handle_logs(
                &state,
                &mut stream,
                job_id,
                which,
                tail_lines,
                max_bytes,
                offset_bytes,
            );
        }
        Request::Follow {
            job_id,
            stream: which,
            tail_lines,
            waiter,
            admin_token,
        } => {
            if let Err(message) = state.check_admin_auth(admin_token.as_deref()) {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
            handle_follow(state, &mut stream, job_id, which, tail_lines, waiter);
        }
        Request::Cancel {
            job_id,
            admin_token,
        } => {
            if let Err(message) = state.check_admin_auth(admin_token.as_deref()) {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
            let outcome = state
                .scheduler
                .lock()
                .unwrap()
                .cancel(job_id, "cancelled by user");
            state.apply_deferred_effects(outcome.effects);
            state.job_done_cv.notify_all();
            let resp = if outcome.found {
                Response::Ok {
                    message: outcome.message,
                }
            } else {
                Response::Error {
                    message: outcome.message,
                }
            };
            let _ = write_response(&mut stream, &resp);
        }
    }
}

struct AcquireArgs {
    mode: Mode,
    priority: i32,
    label: String,
    cwd: String,
    cmd: String,
    client_pid: u32,
    mem_mb: u64,
    locks: Vec<String>,
    after: Vec<JobId>,
    after_any: Vec<JobId>,
    time_limit_secs: Option<u64>,
}

fn handle_acquire(
    state: Arc<DaemonState>,
    mut stream: UnixStream,
    mut reader: BufReader<UnixStream>,
    args: AcquireArgs,
) {
    let (tx, rx) = mpsc::sync_channel(1);
    // Use `peer_pid` (kernel-verified in the daemon's PID namespace) for wakeups;
    // gate client-reported `RegisterPid` on `pid_matches_peer`.
    let peer_pid = sys::peer_pid(&stream);
    let pid_matches_peer = peer_pid.is_some_and(|pid| pid == args.client_pid);
    let client_start_time = peer_pid.and_then(sys::process_start_time);

    let spec = EnqueueSpec {
        mode: args.mode,
        priority: args.priority,
        origin: JobOrigin::Lease,
        label: args.label,
        cwd: args.cwd,
        cmd: args.cmd,
        pid: peer_pid,
        client_start_time,
        mem_mb: args.mem_mb,
        locks: args.locks,
        after: args.after,
        after_any: args.after_any,
        time_limit_secs: args.time_limit_secs,
    };
    let enq = {
        let mut sched = state.scheduler.lock().unwrap();
        match sched.enqueue(spec, Some(tx)) {
            Ok(r) => r,
            Err(message) => {
                let _ = write_response(&mut stream, &Response::Error { message });
                return;
            }
        }
    };
    let job_id = enq.job_id;

    if let Ok(cancel_stream) = stream.try_clone() {
        // Bound cancel notification writes so a non-reading client cannot stall the main loop.
        let _ = cancel_stream.set_write_timeout(Some(Duration::from_millis(200)));
        state
            .lease_cancel_streams
            .lock()
            .unwrap()
            .insert(job_id, cancel_stream);
    }

    if !enq.granted_now {
        let _ = write_response(
            &mut stream,
            &Response::Queued {
                job_id,
                position: enq.position.unwrap_or(1),
                waiting_on: enq.waiting_on,
            },
        );
    }

    state.apply_deferred_effects(enq.effects);

    let Ok(mut ack_stream) = stream.try_clone() else {
        state.finish_and_notify(job_id, None, Some("socket clone failed"));
        return;
    };
    let st_watch = Arc::clone(&state);
    let watch_guard = ConnectionGuard::new(Arc::clone(&state));
    thread::spawn(move || {
        let _watch_guard = watch_guard;
        let run_disconnect = |reason: &str| {
            let target = st_watch
                .scheduler
                .lock()
                .unwrap()
                .begin_disconnect_teardown(job_id, reason);
            if let Some(target) = target {
                st_watch.run_teardown_sync(target, Duration::from_secs(2));
            }
            st_watch.finish_and_notify(job_id, None, Some(reason));
        };
        let mut buf = String::new();
        loop {
            buf.clear();
            match read_bounded_line(&mut reader, &mut buf, MAX_WIRE_LINE_BYTES) {
                Ok(0) | Err(_) => {
                    // Client crashed / SIGKILL'd: kill any orphaned child process tree
                    // synchronously before releasing slots.
                    run_disconnect("client disconnected");
                    break;
                }
                Ok(_) => match serde_json::from_str::<Request>(buf.trim()) {
                    Ok(Request::RegisterPid { child_pid }) => {
                        let verified = if pid_matches_peer && child_pid != std::process::id() {
                            peer_pid.zip(client_start_time).and_then(
                                |(ppid, expected_client_start)| {
                                    if sys::process_start_time(ppid) != Some(expected_client_start)
                                    {
                                        return None;
                                    }
                                    let info = sys::read_proc_info(child_pid)?;
                                    (!info.is_zombie
                                        && info.ppid == ppid
                                        && info.pgid == child_pid
                                        && sys::can_signal_pgrp(child_pid))
                                    .then_some((info.start_time, info.sid))
                                },
                            )
                        } else {
                            None
                        };
                        if let Some((start_time, sid)) = verified {
                            let effects = st_watch.scheduler.lock().unwrap().register_child_pgid(
                                job_id,
                                child_pid,
                                Some(start_time),
                                (sid > 0).then_some(sid),
                            );
                            st_watch.apply_deferred_effects(effects);
                        } else {
                            // Cross-PID-namespace foreground clients deliberately skip PGID
                            // registration, but still start their runtime clock once spawned.
                            st_watch
                                .scheduler
                                .lock()
                                .unwrap()
                                .mark_child_started(job_id);
                        }
                    }
                    Ok(Request::Release { exit_code }) => {
                        let cancel_reason = st_watch.finish_and_notify(job_id, exit_code, None);
                        let reply = match cancel_reason {
                            Some(reason) => Response::Cancelled { job_id, reason },
                            None => Response::Ok {
                                message: format!("released job #{job_id}"),
                            },
                        };
                        let _ = write_response(&mut ack_stream, &reply);
                        break;
                    }
                    _ => {
                        run_disconnect("invalid lease message");
                        break;
                    }
                },
            }
        }
    });

    match rx.recv() {
        Ok(GrantEvent::Granted {
            effective_cpus,
            assigned_cpus,
            qos,
            explicit_cpu_cap,
        }) => {
            // Re-check cancellation right before handing the grant to the client.
            let pre_cancel = {
                let sched = state.scheduler.lock().unwrap();
                if sched.is_running_active(job_id) {
                    None
                } else {
                    Some(
                        sched
                            .cancel_reason_for_running(job_id)
                            .unwrap_or_else(|| "cancelled before start".to_string()),
                    )
                }
            };
            if let Some(reason) = pre_cancel {
                let _ = write_response(
                    &mut stream,
                    &Response::Cancelled {
                        job_id,
                        reason: reason.clone(),
                    },
                );
                let _ = stream.shutdown(Shutdown::Both);
                state.finish_and_notify(job_id, None, Some(&reason));
                return;
            }
            if write_response(
                &mut stream,
                &Response::Granted {
                    job_id,
                    effective_cpus,
                    assigned_cpus,
                    qos,
                    explicit_cpu_cap,
                },
            )
            .is_err()
            {
                state.finish_and_notify(job_id, None, Some("client disconnected"));
            }
        }
        Ok(GrantEvent::Cancelled { reason }) => {
            let _ = write_response(&mut stream, &Response::Cancelled { job_id, reason });
            let _ = stream.shutdown(Shutdown::Both);
            state.lease_cancel_streams.lock().unwrap().remove(&job_id);
        }
        Err(_) => {}
    }
}

struct SubmitArgs {
    mode: Mode,
    priority: i32,
    label: String,
    cwd: String,
    argv: Vec<String>,
    shell: Option<String>,
    env_caps: bool,
    mem_mb: u64,
    locks: Vec<String>,
    after: Vec<JobId>,
    after_any: Vec<JobId>,
    time_limit_secs: Option<u64>,
    env: Option<BTreeMap<String, String>>,
    set_env: BTreeMap<String, String>,
}

fn handle_submit(state: Arc<DaemonState>, stream: &mut UnixStream, args: SubmitArgs) {
    if args.argv.is_empty() && args.shell.is_none() {
        let _ = write_response(
            stream,
            &Response::Error {
                message: "submit requires either argv or shell".to_string(),
            },
        );
        return;
    }

    let cmd_display = args.shell.clone().unwrap_or_else(|| args.argv.join(" "));
    let effective_label = if args.label.is_empty() {
        cmd_display.clone()
    } else {
        args.label
    };

    let spec = EnqueueSpec {
        mode: args.mode,
        priority: args.priority,
        origin: JobOrigin::Managed,
        label: effective_label,
        cwd: args.cwd.clone(),
        cmd: cmd_display,
        pid: None,
        client_start_time: None,
        mem_mb: args.mem_mb,
        locks: args.locks,
        after: args.after,
        after_any: args.after_any,
        time_limit_secs: args.time_limit_secs,
    };

    let exec = ManagedExecSpec {
        mode: args.mode,
        mem_mb: args.mem_mb,
        cwd: args.cwd,
        argv: args.argv,
        shell: args.shell,
        env_caps: args.env_caps,
        env: args.env,
        set_env: args.set_env,
    };

    if !state.scheduler.lock().unwrap().allow_submit() {
        let _ = write_response(
            stream,
            &Response::Error {
                message: "daemon is running in lease-only mode (allow_submit=false); use foreground `ration -- <cmd>` instead".to_string(),
            },
        );
        return;
    }

    let enq = {
        let mut sched = state.scheduler.lock().unwrap();
        match sched.enqueue(spec, None) {
            Ok(r) => {
                state.pending_managed.lock().unwrap().insert(r.job_id, exec);
                r
            }
            Err(message) => {
                let _ = write_response(stream, &Response::Error { message });
                return;
            }
        }
    };
    let job_id = enq.job_id;

    state.apply_deferred_effects(enq.effects);

    let _ = write_response(
        stream,
        &Response::Submitted {
            job_id,
            state: if enq.granted_now {
                JobState::Running
            } else {
                JobState::Queued
            },
            position: enq.position,
        },
    );
}

fn client_disconnected(stream: &UnixStream) -> bool {
    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    if rc > 0 {
        if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            return true;
        }
        if (pfd.revents & libc::POLLIN) != 0 {
            let mut b = [0u8; 1];
            let n = unsafe {
                libc::recv(
                    stream.as_raw_fd(),
                    b.as_mut_ptr().cast::<libc::c_void>(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if n == 0 {
                return true;
            }
        }
    }
    false
}

struct NestedWaitGuard<'a> {
    state: &'a DaemonState,
    waiter_id: JobId,
    target_id: JobId,
}

impl<'a> NestedWaitGuard<'a> {
    fn register(state: &'a DaemonState, waiter_id: JobId, target_id: JobId) -> Self {
        state
            .scheduler
            .lock()
            .unwrap()
            .register_wait(waiter_id, target_id);
        Self {
            state,
            waiter_id,
            target_id,
        }
    }
}

impl Drop for NestedWaitGuard<'_> {
    fn drop(&mut self) {
        self.state
            .scheduler
            .lock()
            .unwrap()
            .unregister_wait(self.waiter_id, self.target_id);
    }
}

struct PinJobGuard<'a> {
    state: &'a DaemonState,
    job_id: JobId,
}

impl<'a> PinJobGuard<'a> {
    fn pin(state: &'a DaemonState, job_id: JobId) -> Self {
        state.scheduler.lock().unwrap().pin_job(job_id);
        Self { state, job_id }
    }
}

impl Drop for PinJobGuard<'_> {
    fn drop(&mut self) {
        let evicted = self.state.scheduler.lock().unwrap().unpin_job(self.job_id);
        self.state.remove_evicted_logs(&evicted);
    }
}

fn handle_wait(
    state: Arc<DaemonState>,
    stream: &mut UnixStream,
    job_id: JobId,
    timeout_secs: Option<u64>,
    waiter: Option<JobId>,
    include_logs: bool,
) {
    let deadline = timeout_secs.and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
    let _waiter_guard = CounterGuard::increment(&state.active_waiters);
    let _pin_guard = PinJobGuard::pin(&state, job_id);
    // Non-blocking `--timeout 0` probes never wait on the target job and must not register a
    // `NestedWaitGuard` edge (which could otherwise race with concurrent deadlock checks).
    let waiter = (timeout_secs != Some(0)).then_some(waiter).flatten();
    let nested_wait = waiter.map(|w| NestedWaitGuard::register(&state, w, job_id));
    let mut last_deadlock_seq: Option<u64> = None;

    let result = {
        let mut sched = state.scheduler.lock().unwrap();
        loop {
            if client_disconnected(stream) {
                return;
            }
            match sched.find_job(job_id) {
                None => break Err(format!("job #{job_id} not found")),
                Some(summary) if summary.state.is_terminal() => break Ok((true, summary)),
                Some(summary) => {
                    // Check expired deadline (e.g. `--timeout 0` nonblocking probe) before
                    // running deadlock detection so status probes never fail as deadlocks.
                    if let Some(dl) = deadline
                        && Instant::now() >= dl
                    {
                        break Ok((false, summary));
                    }
                    if let Some(waiter_id) = waiter {
                        let seq = sched.state_seq();
                        if last_deadlock_seq != Some(seq) {
                            last_deadlock_seq = Some(seq);
                            if let Some(msg) = sched.wait_deadlock(job_id, waiter_id) {
                                break Err(msg);
                            }
                        }
                    }
                    if let Some(dl) = deadline {
                        let now = Instant::now();
                        if now >= dl {
                            break Ok((false, summary));
                        }
                        let wait_for = (dl - now).min(Duration::from_millis(500));
                        let (guard, _) = state.job_done_cv.wait_timeout(sched, wait_for).unwrap();
                        sched = guard;
                    } else {
                        let (guard, _) = state
                            .job_done_cv
                            .wait_timeout(sched, Duration::from_millis(500))
                            .unwrap();
                        sched = guard;
                    }
                }
            }
        }
    };
    // Release the nested-wait edge before post-loop log reads and socket writes.
    drop(nested_wait);

    match result {
        Ok((finished, job)) => {
            let (stdout_tail, stderr_tail) = if include_logs && job.origin == JobOrigin::Managed {
                let (out_path, err_path) = state.log_paths(job_id);
                (
                    read_log_tail(&out_path, Some(200), 65_536),
                    read_log_tail(&err_path, Some(200), 65_536),
                )
            } else {
                (String::new(), String::new())
            };
            let _ = write_response(
                stream,
                &Response::WaitResult {
                    finished,
                    job,
                    stdout_tail,
                    stderr_tail,
                },
            );
        }
        Err(message) => {
            let _ = write_response(stream, &Response::Error { message });
        }
    }
}

fn validate_log_access(
    state: &DaemonState,
    job_id: JobId,
    touch: bool,
) -> Result<(Option<JobSummary>, PathBuf, PathBuf), String> {
    let job = {
        let mut sched = state.scheduler.lock().unwrap();
        if touch {
            sched.touch();
        }
        sched.find_job(job_id)
    };
    if let Some(j) = &job
        && j.origin == JobOrigin::Lease
    {
        return Err(format!(
            "job #{job_id} ran in the foreground; its output was not captured (use `ration submit` to capture logs)"
        ));
    }
    let (out_path, err_path) = state.log_paths(job_id);
    if job.is_none() && !out_path.exists() && !err_path.exists() {
        return Err(format!("job #{job_id} not found"));
    }
    Ok((job, out_path, err_path))
}

fn read_single_log(
    path: &Path,
    enabled: bool,
    offset_bytes: Option<u64>,
    tail_lines: Option<usize>,
    limit: usize,
) -> (String, Option<u64>) {
    if !enabled {
        return (String::new(), None);
    }
    if let Some(off) = offset_bytes {
        let (s, total) = read_log_range(path, off, limit);
        (s, Some(total))
    } else {
        let total = fs::metadata(path).ok().map(|m| m.len());
        (read_log_tail(path, tail_lines, limit), total)
    }
}

fn handle_logs(
    state: &DaemonState,
    stream: &mut UnixStream,
    job_id: JobId,
    which: LogStream,
    tail_lines: Option<usize>,
    max_bytes: Option<usize>,
    offset_bytes: Option<u64>,
) {
    let (_, out_path, err_path) = match validate_log_access(state, job_id, true) {
        Ok(paths) => paths,
        Err(message) => {
            let _ = write_response(stream, &Response::Error { message });
            return;
        }
    };

    let limit = max_bytes.unwrap_or(131_072).min(MAX_WIRE_LINE_BYTES / 4);
    let (stdout, stdout_total_bytes) = read_single_log(
        &out_path,
        matches!(which, LogStream::Stdout | LogStream::Both),
        offset_bytes,
        tail_lines,
        limit,
    );
    let (stderr, stderr_total_bytes) = read_single_log(
        &err_path,
        matches!(which, LogStream::Stderr | LogStream::Both),
        offset_bytes,
        tail_lines,
        limit,
    );

    let _ = write_response(
        stream,
        &Response::LogsResult {
            job_id,
            stdout,
            stderr,
            stdout_total_bytes,
            stderr_total_bytes,
        },
    );
}

fn handle_follow(
    state: Arc<DaemonState>,
    stream: &mut UnixStream,
    job_id: JobId,
    which: LogStream,
    tail_lines: Option<usize>,
    waiter: Option<JobId>,
) {
    let _waiter_guard = CounterGuard::increment(&state.active_waiters);
    // Pin before log validation so history eviction cannot remove the target's summary/logs.
    let _pin_guard = PinJobGuard::pin(&state, job_id);
    let (initial_job, out_path, err_path) = match validate_log_access(&state, job_id, false) {
        Ok(paths) => paths,
        Err(message) => {
            let _ = write_response(stream, &Response::Error { message });
            return;
        }
    };

    let waiter = if initial_job.as_ref().is_some_and(|j| !j.state.is_terminal()) {
        waiter
    } else {
        None
    };
    let mut nested_wait = waiter.map(|w| NestedWaitGuard::register(&state, w, job_id));
    let mut last_deadlock_seq: Option<u64> = None;

    let want_out = matches!(which, LogStream::Stdout | LogStream::Both);
    let want_err = matches!(which, LogStream::Stderr | LogStream::Both);

    let mut out_pos = if want_out {
        initial_follow_offset(&out_path, tail_lines)
    } else {
        0
    };
    let mut err_pos = if want_err {
        initial_follow_offset(&err_path, tail_lines)
    } else {
        0
    };

    let mut last_state = initial_job
        .as_ref()
        .map(|j| j.state)
        .unwrap_or(JobState::Failed);
    let mut last_exit = initial_job.as_ref().and_then(|j| j.exit_code);
    let mut last_cancel_reason = initial_job.as_ref().and_then(|j| j.cancel_reason.clone());

    loop {
        if client_disconnected(stream) {
            break;
        }

        let (job_opt, deadlock) = {
            let sched = state.scheduler.lock().unwrap();
            let job = sched.find_job(job_id);
            let dl = waiter.and_then(|w| {
                let seq = sched.state_seq();
                if last_deadlock_seq != Some(seq) {
                    last_deadlock_seq = Some(seq);
                    sched.wait_deadlock(job_id, w)
                } else {
                    None
                }
            });
            (job, dl)
        };
        if let Some(message) = deadlock {
            let _ = write_response(stream, &Response::Error { message });
            break;
        }
        let is_terminal = match &job_opt {
            Some(job) => {
                last_state = job.state;
                last_exit = job.exit_code;
                last_cancel_reason = job.cancel_reason.clone();
                job.state.is_terminal()
            }
            None => true,
        };
        if is_terminal {
            nested_wait.take();
        }

        let mut sent_any = false;
        if want_out && let Some(chunk) = read_from_offset(&out_path, &mut out_pos, is_terminal) {
            sent_any = true;
            if write_response(
                stream,
                &Response::LogChunk {
                    stream: LogStream::Stdout,
                    data: chunk,
                },
            )
            .is_err()
            {
                break;
            }
        }
        if want_err && let Some(chunk) = read_from_offset(&err_path, &mut err_pos, is_terminal) {
            sent_any = true;
            if write_response(
                stream,
                &Response::LogChunk {
                    stream: LogStream::Stderr,
                    data: chunk,
                },
            )
            .is_err()
            {
                break;
            }
        }

        if is_terminal {
            if !sent_any {
                let (eof_state, eof_exit, eof_reason) = match job_opt {
                    Some(job) => (job.state, job.exit_code, job.cancel_reason),
                    None => (last_state, last_exit.or(Some(1)), last_cancel_reason),
                };
                let _ = write_response(
                    stream,
                    &Response::LogEof {
                        job_id,
                        state: eof_state,
                        exit_code: eof_exit,
                        cancel_reason: eof_reason,
                    },
                );
                break;
            }
        } else if !sent_any {
            let sched = state.scheduler.lock().unwrap();
            let _ = state
                .job_done_cv
                .wait_timeout(sched, Duration::from_millis(100));
        }
    }
}

fn initial_follow_offset(path: &Path, tail_lines: Option<usize>) -> u64 {
    let Some(n) = tail_lines else {
        return 0;
    };
    let Ok(mut file) = fs::File::open(path) else {
        return 0;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return 0;
    };
    if n == 0 || len == 0 {
        return len;
    }

    const BLOCK: u64 = 8192;
    let mut pos = len;
    let mut lines_found = 0usize;
    let mut buf = [0u8; BLOCK as usize];

    while pos > 0 {
        let start = pos.saturating_sub(BLOCK);
        let to_read = (pos - start) as usize;
        if file.seek(SeekFrom::Start(start)).is_err()
            || file.read_exact(&mut buf[..to_read]).is_err()
        {
            return 0;
        }
        for idx in (0..to_read).rev() {
            let abs = start + idx as u64;
            if buf[idx] == b'\n' && abs + 1 < len {
                lines_found += 1;
                if lines_found == n {
                    return abs + 1;
                }
            }
        }
        pos = start;
    }
    0
}

fn parse_log_job_id(name: &std::ffi::OsStr) -> Option<JobId> {
    let s = name.to_string_lossy();
    let rest = s.strip_prefix("job-")?;
    let id_str = rest
        .strip_suffix(".out")
        .or_else(|| rest.strip_suffix(".err"))
        .or_else(|| rest.strip_suffix(".json"))?;
    id_str.parse::<JobId>().ok()
}

fn matching_live_orphan(summary: &JobSummary) -> Option<JobTarget> {
    let pid = summary.pid?;
    let expected_start = summary.pid_start_time?;
    // Skip leaderless sessions (root already gone/reaped) to avoid SID-reuse kills.
    let info = sys::read_proc_info(pid)?;
    if info.is_zombie
        || info.start_time != expected_start
        || info.pgid != pid
        || unsafe { libc::kill(pid as libc::pid_t, 0) } != 0
    {
        return None;
    }
    Some(JobTarget {
        root_pid: pid,
        root_start_time: Some(expected_start),
        root_sid: (info.sid == pid).then_some(pid),
        pinned: false,
    })
}

/// Read persisted terminal job summaries from `logs_dir` without modifying files or starting a daemon.
pub fn load_recent_readonly(logs_dir: &Path) -> Vec<JobSummary> {
    let mut summaries = Vec::new();
    for entry in fs::read_dir(logs_dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if parse_log_job_id(&name).is_none() || !name.as_encoded_bytes().ends_with(b".json") {
            continue;
        }
        if let Ok(bytes) = fs::read(entry.path())
            && let Ok(summary) = serde_json::from_slice::<JobSummary>(&bytes)
            && summary.state.is_terminal()
        {
            summaries.push(summary);
        }
    }
    summaries.sort_by_key(|s| std::cmp::Reverse((s.finished_at, s.id)));
    summaries.truncate(MAX_HISTORY);
    summaries
}

/// Load the most recently finished jobs' summaries, newest first, recover any non-terminal
/// summaries left behind by an unclean exit (terminating verified live orphans first), and
/// delete all other job files.
fn load_and_prune_history(logs_dir: &Path) -> (Vec<JobSummary>, JobId) {
    let mut max_id: JobId = 0;
    let mut files = Vec::new();
    let mut summaries: Vec<JobSummary> = Vec::new();
    let mut orphans_to_kill = Vec::new();
    let mut recovered_unknown = BTreeSet::new();
    let mut recovered_cancelled = BTreeSet::new();
    let now = sys::now_unix_secs();

    for entry in fs::read_dir(logs_dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(id) = parse_log_job_id(&name) else {
            continue;
        };
        max_id = max_id.max(id);
        if name.as_encoded_bytes().ends_with(b".json")
            && let Ok(bytes) = fs::read(entry.path())
            && let Ok(mut summary) = serde_json::from_slice::<JobSummary>(&bytes)
        {
            match summary.state {
                JobState::Running => {
                    if let Some(target) = matching_live_orphan(&summary) {
                        orphans_to_kill.push(target);
                        summary.state = JobState::Cancelled;
                        summary.finished_at = Some(now);
                        summary.cancel_reason =
                            Some("daemon exited while job was running".to_string());
                        recovered_cancelled.insert(summary.id);
                    } else {
                        summary.state = JobState::Failed;
                        summary.finished_at = Some(now);
                        recovered_unknown.insert(summary.id);
                    }
                }
                JobState::Queued => {
                    summary.state = JobState::Cancelled;
                    summary.finished_at = Some(now);
                    summary.cancel_reason = Some("daemon exited before job started".to_string());
                    recovered_cancelled.insert(summary.id);
                }
                JobState::Completed | JobState::Failed | JobState::Cancelled => {}
            }
            summaries.push(summary);
        }
        files.push((id, entry.path()));
    }

    // Terminate surviving submitted orphans before returning so no new job runs alongside them.
    let kill_handles: Vec<_> = orphans_to_kill
        .into_iter()
        .map(|target| {
            thread::spawn(move || {
                sys::kill_job_graceful(target, Duration::from_secs(2), None, None);
            })
        })
        .collect();
    for handle in kill_handles {
        let _ = handle.join();
    }

    let all_parsed_ids: BTreeSet<JobId> = summaries.iter().map(|s| s.id).collect();
    summaries.sort_by_key(|s| std::cmp::Reverse((s.finished_at, s.id)));
    summaries.truncate(MAX_HISTORY);
    let retained_ids: BTreeSet<JobId> = summaries.iter().map(|s| s.id).collect();
    let oldest_retained_id = retained_ids.iter().next().copied();
    for (id, path) in files {
        if retained_ids.contains(&id) {
            continue;
        }
        // Always prune jobs whose summaries were evicted by MAX_HISTORY. Preserve orphaned
        // `.out`/`.err` logs whose `.json` failed to persist unless history is full and older.
        let pruned_summary = all_parsed_ids.contains(&id);
        let stale_orphan =
            summaries.len() >= MAX_HISTORY && oldest_retained_id.is_some_and(|oldest| id < oldest);
        if pruned_summary || stale_orphan {
            let _ = fs::remove_file(path);
        }
    }
    for summary in &summaries {
        let is_unknown = recovered_unknown.contains(&summary.id);
        if is_unknown || recovered_cancelled.contains(&summary.id) {
            if let Ok(bytes) = serde_json::to_vec(summary) {
                let _ = write_private_atomic(
                    &logs_dir.join(format!("job-{}.json", summary.id)),
                    &bytes,
                );
            }
            if is_unknown
                && let Ok(mut f) = sys::create_private_file(
                    &logs_dir.join(format!("job-{}.err", summary.id)),
                    true,
                )
            {
                let _ = writeln!(
                    f,
                    "[ration] daemon exited while job was running; final status is unknown"
                );
            }
        }
    }
    (summaries, max_id)
}

fn write_private_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    sys::create_private_file(&tmp, false)?.write_all(data)?;
    fs::rename(tmp, path)
}

fn read_from_offset(path: &Path, pos: &mut u64, eof_final: bool) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < *pos {
        *pos = 0;
    }
    if len <= *pos {
        return None;
    }
    file.seek(SeekFrom::Start(*pos)).ok()?;
    let to_read = (len - *pos).min(65_536) as usize;
    let mut buf = vec![0u8; to_read];
    let n = file.read(&mut buf).ok()?;
    if n == 0 {
        return None;
    }
    buf.truncate(n);

    // Only emit trailing incomplete UTF-8 bytes once we have reached the actual end of a finished
    // file; a finished file larger than 64 KiB still requires multiple chunk reads.
    let at_eof = eof_final && (*pos + buf.len() as u64 >= len);
    if !at_eof {
        let valid_len = utf8_complete_prefix_len(&buf);
        if valid_len == 0 {
            return None;
        }
        buf.truncate(valid_len);
    }

    *pos += buf.len() as u64;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn utf8_complete_prefix_len(buf: &[u8]) -> usize {
    if buf.is_empty() {
        return 0;
    }
    let tail_start = buf.len().saturating_sub(3);
    for i in (tail_start..buf.len()).rev() {
        let b = buf[i];
        if b < 0x80 {
            return buf.len();
        }
        if (b & 0xC0) != 0x80 {
            let expected = if (b & 0xE0) == 0xC0 {
                2
            } else if (b & 0xF0) == 0xE0 {
                3
            } else if (b & 0xF8) == 0xF0 {
                4
            } else {
                return buf.len();
            };
            let available = buf.len() - i;
            return if available < expected { i } else { buf.len() };
        }
    }
    buf.len()
}

fn read_log_range(path: &Path, offset: u64, max_bytes: usize) -> (String, u64) {
    let Ok(mut file) = fs::File::open(path) else {
        return (String::new(), 0);
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return (String::new(), 0);
    };
    if offset >= len || max_bytes == 0 {
        return (String::new(), len);
    }
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return (String::new(), len);
    }
    let to_read = (len - offset).min(max_bytes as u64) as usize;
    let mut buf = vec![0u8; to_read];
    let Ok(n) = file.read(&mut buf) else {
        return (String::new(), len);
    };
    buf.truncate(n);
    if offset + (buf.len() as u64) < len {
        let valid_len = utf8_complete_prefix_len(&buf);
        if valid_len > 0 {
            buf.truncate(valid_len);
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), len)
}

fn read_log_tail(path: &Path, tail_lines: Option<usize>, max_bytes: usize) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let len = meta.len() as usize;
    let start = len.saturating_sub(max_bytes);
    if start > 0 && file.seek(SeekFrom::Start(start as u64)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(len.saturating_sub(start).min(max_bytes));
    // Strictly bound read even if a running job is rapidly appending bytes.
    if file.take(max_bytes as u64).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    let mut truncated = start > 0;
    if start > 0 {
        let body = match text.find('\n') {
            Some(pos) if pos + 1 < text.len() => &text[pos + 1..],
            _ => text.as_str(),
        };
        text = body.to_string();
    }
    if let Some(n) = tail_lines {
        if n == 0 {
            return String::new();
        }
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() > n {
            truncated = true;
            text = lines[lines.len() - n..].join("\n");
            if !text.is_empty() {
                text.push('\n');
            }
        }
    }
    if truncated {
        format!("...[truncated]...\n{text}")
    } else {
        text
    }
}

fn write_response(stream: &mut UnixStream, resp: &Response) -> io::Result<()> {
    let mut json = serde_json::to_string(resp).map_err(io::Error::other)?;
    json.push('\n');
    stream.write_all(json.as_bytes())?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::{MAX_HISTORY, load_and_prune_history, read_from_offset, read_log_tail};
    use crate::protocol::{JobOrigin, JobState, JobSummary, Mode};

    #[test]
    fn load_and_prune_history_retains_latest_max_history_jobs() {
        let dir = std::env::temp_dir().join(format!("rationd-prune-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let total = (MAX_HISTORY + 10) as u64;
        for id in 1..=total {
            let summary = JobSummary {
                id,
                mode: Mode::Shared { cpus: Some(1) },
                effective_cpus: 1,
                assigned_cpus: Vec::new(),
                mem_mb: 0,
                locks: Vec::new(),
                after: Vec::new(),
                after_any: Vec::new(),
                priority: 0,
                origin: JobOrigin::Managed,
                state: JobState::Completed,
                label: format!("job-{id}"),
                cwd: "/tmp".into(),
                cmd: "true".into(),
                pid: None,
                pid_start_time: None,
                submitted_at: id,
                started_at: Some(id),
                finished_at: Some(id),
                exit_code: Some(0),
                cancel_reason: None,
                waiting_on: None,
                cancelling: false,
            };
            std::fs::write(
                dir.join(format!("job-{id}.json")),
                serde_json::to_vec(&summary).unwrap(),
            )
            .unwrap();
            std::fs::write(dir.join(format!("job-{id}.out")), "").unwrap();
        }

        let (kept, max_id) = load_and_prune_history(&dir);
        assert_eq!(max_id, total);
        assert_eq!(kept.len(), MAX_HISTORY);
        assert_eq!(kept.first().unwrap().id, total);
        assert_eq!(kept.last().unwrap().id, total - MAX_HISTORY as u64 + 1);
        let out_count = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "out"))
            .count();
        assert_eq!(out_count, MAX_HISTORY);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_log_tail_keeps_a_line_longer_than_the_limit() {
        let path = std::env::temp_dir().join(format!("rationd-log-tail-{}", std::process::id()));
        std::fs::write(&path, format!("{}\n", "x".repeat(200))).unwrap();
        let got = read_log_tail(&path, Some(200), 64);
        let _ = std::fs::remove_file(&path);
        assert_eq!(got, format!("...[truncated]...\n{}\n", "x".repeat(63)));
    }

    #[test]
    fn read_log_tail_marks_line_truncation_and_preserves_marker_with_byte_truncation() {
        let path =
            std::env::temp_dir().join(format!("rationd-log-tail-lines-{}", std::process::id()));
        let content: String = (1..=10).map(|i| format!("line-{i}\n")).collect();
        std::fs::write(&path, &content).unwrap();

        // Line-only truncation (file < max_bytes) must still include truncation marker.
        let got = read_log_tail(&path, Some(3), 4096);
        assert_eq!(got, "...[truncated]...\nline-8\nline-9\nline-10\n");

        // Byte + line truncation must keep the marker at the top instead of slicing it off.
        let got_both = read_log_tail(&path, Some(2), 40);
        assert_eq!(got_both, "...[truncated]...\nline-9\nline-10\n");

        // Zero tail_lines returns empty.
        assert_eq!(read_log_tail(&path, Some(0), 4096), "");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_from_offset_preserves_utf8_across_64k_boundary_on_finished_file() {
        let path = std::env::temp_dir().join(format!("rationd-utf8-64k-{}", std::process::id()));
        let mut expected = "a".repeat(65_535);
        expected.push('é'); // 2-byte UTF-8 straddling byte 65535..65537
        expected.push_str("tail\n");
        std::fs::write(&path, &expected).unwrap();

        let mut pos = 0u64;
        let mut collected = String::new();
        while let Some(chunk) = read_from_offset(&path, &mut pos, true) {
            collected.push_str(&chunk);
        }
        let _ = std::fs::remove_file(&path);
        assert_eq!(collected, expected);
    }
}
