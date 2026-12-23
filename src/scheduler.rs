use crate::config::{ResolvedQos, default_budget_cpus, format_mem_mb, format_mem_mb_exact};
use crate::cpuset::{self, CpuPool};
use crate::protocol::{JobId, JobOrigin, JobState, JobSummary, Mode, StatusSnapshot};
use crate::sys::{HardwareInfo, JobTarget, now_unix_secs};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

pub const MAX_HISTORY: usize = 64;

#[derive(Debug, Clone)]
pub enum GrantEvent {
    Granted {
        effective_cpus: u32,
        assigned_cpus: Vec<u32>,
        qos: ResolvedQos,
        explicit_cpu_cap: bool,
    },
    Cancelled {
        reason: String,
    },
}

/// Deferred notification to send outside the scheduler mutex.
#[derive(Debug)]
pub struct PendingNotification {
    pub job_id: JobId,
    pub tx: SyncSender<GrantEvent>,
    pub event: GrantEvent,
}

#[derive(Debug, Clone)]
pub struct ManagedGrant {
    pub job_id: JobId,
    pub effective_cpus: u32,
    pub assigned_cpus: Vec<u32>,
    pub qos: ResolvedQos,
    pub explicit_cpu_cap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillTarget {
    pub job_id: JobId,
    pub target: JobTarget,
    pub wake_pid: Option<(u32, u64)>,
}

/// Deferred side effects executed outside the scheduler mutex by `DaemonState::apply_deferred_effects`.
#[derive(Debug, Default)]
pub struct SideEffects {
    pub kill_targets: Vec<KillTarget>,
    pub wake_pids: Vec<(u32, u64)>,
    pub cancel_lease_ids: Vec<(JobId, String)>,
    pub notifications: Vec<PendingNotification>,
    pub managed_grants: Vec<ManagedGrant>,
    pub cancelled_managed_ids: Vec<JobId>,
    pub evicted_log_ids: Vec<JobId>,
    pub persist_summaries: Vec<JobSummary>,
    pub next_id: Option<JobId>,
}

impl SideEffects {
    pub fn is_empty(&self) -> bool {
        self.kill_targets.is_empty()
            && self.wake_pids.is_empty()
            && self.cancel_lease_ids.is_empty()
            && self.notifications.is_empty()
            && self.managed_grants.is_empty()
            && self.cancelled_managed_ids.is_empty()
            && self.evicted_log_ids.is_empty()
            && self.persist_summaries.is_empty()
            && self.next_id.is_none()
    }

    fn extend(&mut self, other: SideEffects) {
        self.kill_targets.extend(other.kill_targets);
        self.wake_pids.extend(other.wake_pids);
        self.cancel_lease_ids.extend(other.cancel_lease_ids);
        self.notifications.extend(other.notifications);
        self.managed_grants.extend(other.managed_grants);
        self.cancelled_managed_ids
            .extend(other.cancelled_managed_ids);
        self.evicted_log_ids.extend(other.evicted_log_ids);
        self.persist_summaries.extend(other.persist_summaries);
        if let Some(next_id) = other.next_id {
            self.next_id = Some(self.next_id.map_or(next_id, |cur| cur.max(next_id)));
        }
    }
}

#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub initial_next_id: JobId,
    pub max_cpus: u32,
    pub env_max_cpus: Option<u32>,
    pub default_cpus: Option<u32>,
    pub max_mem_mb: Option<u64>,
    pub env_max_mem_mb: Option<u64>,
    pub cpu_pool: CpuPool,
    pub shared_qos: ResolvedQos,
    pub hardware: HardwareInfo,
    pub hostname: String,
    pub idle_secs: u64,
    pub allow_submit: bool,
    pub disable_auto_exit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetPlan {
    pub persist_cpus: Option<u32>,
    pub persist_mem_mb: Option<u64>,
    pub reset: bool,
}

#[derive(Debug, Clone)]
pub struct EnqueueSpec {
    pub mode: Mode,
    pub priority: i32,
    pub origin: JobOrigin,
    pub label: String,
    pub cwd: String,
    pub cmd: String,
    pub pid: Option<u32>,
    pub client_start_time: Option<u64>,
    pub mem_mb: u64,
    pub locks: Vec<String>,
    pub after: Vec<JobId>,
    pub after_any: Vec<JobId>,
    pub time_limit_secs: Option<u64>,
}

#[derive(Debug, Clone)]
struct WaitingJob {
    summary: JobSummary,
    client_start_time: Option<u64>,
    /// Only currently active/queued upstream dependencies (immune to `recent` eviction / `clean`).
    pending_after: BTreeSet<JobId>,
    pending_after_any: BTreeSet<JobId>,
    dep_failed_reason: Option<String>,
    time_limit_secs: Option<u64>,
    tx: Option<SyncSender<GrantEvent>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TeardownState {
    None,
    ClientOwned,
    DaemonInProgress,
    DaemonDone,
}

#[derive(Debug, Clone)]
struct RunningJob {
    summary: JobSummary,
    client_pid: Option<u32>,
    client_start_time: Option<u64>,
    child_pgid: Option<u32>,
    child_sid: Option<u32>,
    deadline: Option<(u64, Instant)>,
    cancel_reason: Option<String>,
    root_exited: bool,
    teardown: TeardownState,
}

impl RunningJob {
    fn kill_target(&self, job_id: JobId, pgid: u32) -> KillTarget {
        let is_managed = self.summary.origin == JobOrigin::Managed;
        KillTarget {
            job_id,
            target: JobTarget {
                root_pid: pgid,
                root_start_time: self.summary.pid_start_time,
                root_sid: self.child_sid,
                pinned: is_managed,
            },
            wake_pid: (!is_managed)
                .then(|| self.client_pid.zip(self.client_start_time))
                .flatten(),
        }
    }
}

#[derive(Debug)]
pub struct CancelOutcome {
    pub found: bool,
    pub message: String,
    pub effects: SideEffects,
}

#[derive(Debug)]
pub struct EnqueueResult {
    pub job_id: JobId,
    pub granted_now: bool,
    pub position: Option<usize>,
    pub waiting_on: Option<String>,
    pub effects: SideEffects,
}

#[derive(Debug)]
pub struct ShutdownPlan {
    pub cancelled_submitted: usize,
    pub running_foreground: usize,
    pub effects: SideEffects,
}

#[derive(Default)]
struct QueueFrontier {
    blocked_locks: BTreeSet<String>,
    cpu_barrier: bool,
    mem_barrier: bool,
    mem_short: bool,
}

impl QueueFrontier {
    fn lock_blocked(&self, held_locks: &BTreeMap<String, JobId>, locks: &[String]) -> bool {
        locks
            .iter()
            .any(|l| held_locks.contains_key(l) || self.blocked_locks.contains(l))
    }

    fn record_locks(&mut self, locks: &[String]) {
        for l in locks {
            self.blocked_locks.insert(l.clone());
        }
    }

    /// Check whether a ready shared job fits behind the current frontier.
    /// Returns `true` if runnable, or `false` after recording any barriers/reservations.
    fn try_admit_shared(
        &mut self,
        w: &WaitingJob,
        shared_used_cpus: u32,
        used_mem_mb: u64,
        max_cpus: u32,
        max_mem_mb: Option<u64>,
    ) -> bool {
        let needed_cpus = w.summary.effective_cpus;
        let needed_mem = w.summary.mem_mb;
        let cpu_fits = needed_cpus == 0
            || (!self.cpu_barrier && shared_used_cpus.saturating_add(needed_cpus) <= max_cpus);
        let mem_exceeds = needed_mem > 0
            && max_mem_mb.is_some_and(|max_mem| used_mem_mb.saturating_add(needed_mem) > max_mem);
        let mem_fits = needed_mem == 0 || (!self.mem_barrier && !mem_exceeds);
        if cpu_fits && mem_fits {
            return true;
        }
        if needed_cpus > 0 {
            self.cpu_barrier = true;
        }
        if needed_mem > 0 && max_mem_mb.is_some() {
            self.mem_barrier = true;
            if mem_exceeds {
                self.mem_short = true;
            }
        }
        self.record_locks(&w.summary.locks);
        false
    }
}

#[derive(Clone)]
pub struct Scheduler {
    next_id: JobId,
    max_cpus: u32,
    env_max_cpus: Option<u32>,
    default_cpus: Option<u32>,
    max_mem_mb: Option<u64>,
    env_max_mem_mb: Option<u64>,
    cpu_pool: CpuPool,
    exclusive_active: Option<JobId>,
    paused: bool,
    shutting_down: bool,
    shared_qos: ResolvedQos,
    hardware: HardwareInfo,
    hostname: String,
    idle_secs: u64,
    allow_submit: bool,
    disable_auto_exit: bool,
    state_seq: u64,
    started_at: Instant,
    last_activity: Instant,
    running: BTreeMap<JobId, RunningJob>,
    held_locks: BTreeMap<String, JobId>,
    active_waits: BTreeMap<JobId, Vec<JobId>>,
    pinned_jobs: BTreeMap<JobId, usize>,
    queue: VecDeque<WaitingJob>,
    recent: VecDeque<JobSummary>,
}

impl Scheduler {
    pub fn new(cfg: SchedulerConfig) -> Self {
        let now = Instant::now();
        let max_cpus = if !cfg.cpu_pool.is_empty() {
            cfg.max_cpus.clamp(1, cfg.cpu_pool.len() as u32)
        } else {
            cfg.max_cpus.max(1)
        };
        Self {
            next_id: cfg.initial_next_id.max(1),
            max_cpus,
            env_max_cpus: cfg.env_max_cpus,
            default_cpus: cfg.default_cpus,
            max_mem_mb: cfg.max_mem_mb,
            env_max_mem_mb: cfg.env_max_mem_mb,
            cpu_pool: cfg.cpu_pool,
            exclusive_active: None,
            paused: false,
            shutting_down: false,
            shared_qos: cfg.shared_qos,
            hardware: cfg.hardware,
            hostname: cfg.hostname,
            idle_secs: cfg.idle_secs,
            allow_submit: cfg.allow_submit,
            disable_auto_exit: cfg.disable_auto_exit,
            state_seq: 0,
            started_at: now,
            last_activity: now,
            running: BTreeMap::new(),
            held_locks: BTreeMap::new(),
            active_waits: BTreeMap::new(),
            pinned_jobs: BTreeMap::new(),
            queue: VecDeque::new(),
            recent: VecDeque::new(),
        }
    }

    pub fn has_active_teardowns(&self) -> bool {
        self.running
            .values()
            .any(|r| r.teardown == TeardownState::DaemonInProgress)
    }

    pub fn allow_submit(&self) -> bool {
        self.allow_submit
    }

    pub fn state_seq(&self) -> u64 {
        self.state_seq
    }

    fn bump_seq(&mut self) {
        self.state_seq = self.state_seq.wrapping_add(1);
    }

    pub fn pin_job(&mut self, job_id: JobId) {
        *self.pinned_jobs.entry(job_id).or_insert(0) += 1;
    }

    pub fn unpin_job(&mut self, job_id: JobId) -> Vec<JobId> {
        if let Some(count) = self.pinned_jobs.get_mut(&job_id) {
            if *count > 1 {
                *count -= 1;
                return Vec::new();
            }
            self.pinned_jobs.remove(&job_id);
        }
        let mut evicted = Vec::new();
        self.evict_excess_recent(JobOrigin::Managed, &mut evicted);
        self.evict_excess_recent(JobOrigin::Lease, &mut evicted);
        evicted
    }

    pub fn restore_recent(&mut self, summaries: Vec<JobSummary>) {
        self.recent = summaries.into();
    }

    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    pub fn is_idle_for_shutdown(
        &self,
        active_connections: usize,
        active_waiters: usize,
        ignore_idle_timer: bool,
    ) -> bool {
        !self.disable_auto_exit
            && !self.paused
            && self.running.is_empty()
            && self.queue.is_empty()
            && active_connections == 0
            && active_waiters == 0
            && (ignore_idle_timer
                || (self.idle_secs > 0 && self.last_activity.elapsed().as_secs() >= self.idle_secs))
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    pub fn is_busy(&self) -> bool {
        !self.running.is_empty() || !self.queue.is_empty()
    }

    pub fn is_running_active(&self, job_id: JobId) -> bool {
        self.running
            .get(&job_id)
            .is_some_and(|r| r.cancel_reason.is_none())
    }

    pub fn cancel_reason_for_running(&self, job_id: JobId) -> Option<String> {
        self.running
            .get(&job_id)
            .and_then(|r| r.cancel_reason.clone())
    }

    pub fn register_wait(&mut self, waiter_id: JobId, target_id: JobId) {
        self.active_waits
            .entry(waiter_id)
            .or_default()
            .push(target_id);
        self.bump_seq();
    }

    pub fn unregister_wait(&mut self, waiter_id: JobId, target_id: JobId) {
        if let Some(targets) = self.active_waits.get_mut(&waiter_id) {
            if let Some(pos) = targets.iter().position(|&id| id == target_id) {
                targets.swap_remove(pos);
            }
            if targets.is_empty() {
                self.active_waits.remove(&waiter_id);
            }
            self.bump_seq();
        }
    }

    fn is_unfinished(&self, job_id: JobId) -> bool {
        self.running.contains_key(&job_id) || self.queue.iter().any(|w| w.summary.id == job_id)
    }

    /// Return an error if waiting on `job_id` from running `waiter_id` is provably deadlocked:
    /// self-wait, a cycle among waiting jobs, or a queued job that cannot start while `waiter_id`
    /// holds its slot.
    pub fn wait_deadlock(&self, job_id: JobId, waiter_id: JobId) -> Option<String> {
        if !self.running.contains_key(&waiter_id) {
            return None;
        }
        if job_id == waiter_id {
            return Some(format!("job #{waiter_id} cannot wait for itself"));
        }

        // Detect wait cycles among active jobs (e.g. A waits on B while B waits on A).
        let mut stack = vec![job_id];
        let mut visited = BTreeSet::new();
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if let Some(targets) = self.active_waits.get(&cur) {
                for &t in targets {
                    if t == waiter_id {
                        return Some(format!(
                            "job #{job_id} is already waiting on job #{waiter_id}, so waiting for #{job_id} would deadlock"
                        ));
                    }
                    if self.is_unfinished(t) {
                        stack.push(t);
                    }
                }
            }
        }

        if !self.queue.iter().any(|w| w.summary.id == job_id) {
            return None;
        }

        // Best-case simulation: unpause and finish every running job that is not `waiter_id` and
        // has no active nested wait on an unfinished job, iterating to a fixed point so jobs
        // waiting on something that finishes are released in turn. If `job_id` stays queued,
        // nothing else can clear it while `waiter_id` holds its slot.
        let held = BTreeSet::from([waiter_id]);
        let sim = self.simulate_fixed_point_without(&held);

        let blocked = sim.queue.iter().any(|w| w.summary.id == job_id);
        blocked.then(|| {
            format!(
                "job #{job_id} cannot start until job #{waiter_id} finishes, and job #{waiter_id} is waiting for it"
            )
        })
    }

    fn simulate_fixed_point_without(&self, held: &BTreeSet<JobId>) -> Self {
        let mut sim = self.clone();
        sim.paused = false;
        let _ = sim.dispatch();
        loop {
            let ready: Vec<JobId> =
                sim.running
                    .keys()
                    .copied()
                    .filter(|id| {
                        !held.contains(id)
                            && !sim.active_waits.get(id).is_some_and(|targets| {
                                targets.iter().any(|&t| sim.is_unfinished(t))
                            })
                    })
                    .collect();
            if ready.is_empty() {
                break;
            }
            for id in ready {
                let _ = sim.finish(id, Some(0), None);
            }
        }
        sim
    }

    fn start_daemon_teardown(&mut self, job_id: JobId) -> Option<KillTarget> {
        let job = self.running.get_mut(&job_id)?;
        if job.teardown != TeardownState::None {
            return None;
        }
        let pgid = job.child_pgid?;
        job.teardown = TeardownState::DaemonInProgress;
        Some(job.kill_target(job_id, pgid))
    }

    /// Mark a running lease job as cancelling on client disconnect, failed cancel delivery, or
    /// protocol error and return a kill target if the caller should run a daemon teardown.
    pub fn begin_disconnect_teardown(&mut self, job_id: JobId, reason: &str) -> Option<KillTarget> {
        let job = self.running.get_mut(&job_id)?;
        job.cancel_reason.get_or_insert_with(|| reason.to_string());
        if job.teardown == TeardownState::ClientOwned {
            // Reclaim ownership from a disconnected/unnotifiable client so either an already
            // registered `child_pgid` or a racing late `RegisterPid` can run daemon teardown.
            job.teardown = TeardownState::None;
        }
        let mut target = self.start_daemon_teardown(job_id)?;
        target.wake_pid = None;
        Some(target)
    }

    /// Record that a managed job's root child exited (observed via `WNOWAIT`, still unreaped).
    pub fn report_managed_root_exited(&mut self, job_id: JobId) {
        if let Some(job) = self.running.get_mut(&job_id) {
            job.root_exited = true;
        }
    }

    /// Mark an in-flight daemon teardown as done so a waiting worker or lease `Release` can finish.
    pub fn report_teardown_done(&mut self, job_id: JobId) {
        if let Some(job) = self.running.get_mut(&job_id)
            && job.teardown == TeardownState::DaemonInProgress
        {
            job.teardown = TeardownState::DaemonDone;
        }
    }

    pub fn is_teardown_in_progress(&self, job_id: JobId) -> bool {
        self.running
            .get(&job_id)
            .is_some_and(|r| r.teardown == TeardownState::DaemonInProgress)
    }

    /// Mark the scheduler as shutting down so concurrent releases or cancellations cannot
    /// dispatch queued work while shutdown acquires filesystem locks.
    pub fn mark_shutting_down(&mut self) {
        self.shutting_down = true;
    }

    /// Transition to shutdown: block new enqueues/dispatches, cancel queued jobs,
    /// and mark running submitted jobs for teardown.
    pub fn begin_shutdown(&mut self) -> ShutdownPlan {
        self.shutting_down = true;
        let mut effects = SideEffects::default();
        let mut cancelled_submitted = 0usize;
        let mut running_foreground = 0usize;
        let reason = "daemon shutting down";

        while let Some(mut waiter) = self.queue.pop_front() {
            let id = waiter.summary.id;
            if let Some(tx) = waiter.tx {
                effects.notifications.push(PendingNotification {
                    job_id: id,
                    tx,
                    event: GrantEvent::Cancelled {
                        reason: reason.to_string(),
                    },
                });
            } else {
                effects.cancelled_managed_ids.push(id);
            }
            if waiter.summary.origin == JobOrigin::Managed {
                cancelled_submitted += 1;
                waiter.summary.state = JobState::Cancelled;
                waiter.summary.finished_at = Some(now_unix_secs());
                waiter.summary.cancel_reason = Some(reason.to_string());
                self.push_recent(waiter.summary, &mut effects);
            }
        }

        let mut managed_to_kill = Vec::new();
        for running in self.running.values_mut() {
            match running.summary.origin {
                JobOrigin::Managed => {
                    if !running.root_exited || running.teardown == TeardownState::DaemonInProgress {
                        cancelled_submitted += 1;
                        running
                            .cancel_reason
                            .get_or_insert_with(|| reason.to_string());
                        managed_to_kill.push(running.summary.id);
                    }
                }
                JobOrigin::Lease => {
                    running_foreground += 1;
                }
            }
        }
        for job_id in managed_to_kill {
            if let Some(target) = self.start_daemon_teardown(job_id) {
                effects.kill_targets.push(target);
            }
        }

        effects.next_id = Some(self.next_id);
        ShutdownPlan {
            cancelled_submitted,
            running_foreground,
            effects,
        }
    }

    fn shared_used_cpus(&self) -> u32 {
        self.running
            .values()
            .filter(|r| !r.summary.mode.is_exclusive())
            .fold(0u32, |acc, r| acc.saturating_add(r.summary.effective_cpus))
    }

    fn used_mem_mb(&self) -> u64 {
        self.running
            .values()
            .fold(0u64, |acc, r| acc.saturating_add(r.summary.mem_mb))
    }

    fn effective_cpus_for(&self, mode: Mode) -> u32 {
        let ceiling = self.max_cpus.max(1);
        match mode {
            Mode::Shared { cpus } => match cpus.or(self.default_cpus) {
                Some(0) => 0,
                Some(req) => req.clamp(1, ceiling),
                None => ceiling,
            },
            Mode::Exclusive { cpus } => match cpus {
                Some(req) => req.clamp(1, ceiling),
                None => ceiling,
            },
        }
    }

    fn has_explicit_cpu_cap(&self, mode: Mode) -> bool {
        match mode {
            Mode::Shared { cpus: Some(n) } => n > 0,
            Mode::Shared { cpus: None } => self.default_cpus.is_some_and(|d| d > 0),
            Mode::Exclusive { cpus: Some(n) } => n > 0,
            Mode::Exclusive { cpus: None } => false,
        }
    }

    fn find_job_state(&self, job_id: JobId) -> Option<JobState> {
        if let Some(r) = self.running.get(&job_id) {
            return Some(r.summary.state);
        }
        if let Some(w) = self.queue.iter().find(|w| w.summary.id == job_id) {
            return Some(w.summary.state);
        }
        self.recent.iter().find(|h| h.id == job_id).map(|h| h.state)
    }

    fn resolve_initial_deps(
        &self,
        after: &[JobId],
        after_any: &[JobId],
    ) -> Result<(BTreeSet<JobId>, BTreeSet<JobId>), String> {
        let mut pending_after = BTreeSet::new();
        let mut pending_after_any = BTreeSet::new();

        for &dep_id in after {
            match self.find_job_state(dep_id) {
                Some(JobState::Completed) => {}
                Some(JobState::Failed) => {
                    return Err(format!("dependency #{dep_id} failed"));
                }
                Some(JobState::Cancelled) => {
                    return Err(format!("dependency #{dep_id} was cancelled"));
                }
                Some(JobState::Queued | JobState::Running) => {
                    pending_after.insert(dep_id);
                }
                None => {
                    return Err(format!("dependency #{dep_id} not found"));
                }
            }
        }
        for &dep_id in after_any {
            match self.find_job_state(dep_id) {
                Some(JobState::Completed | JobState::Failed | JobState::Cancelled) => {}
                Some(JobState::Queued | JobState::Running) => {
                    pending_after_any.insert(dep_id);
                }
                None => {
                    return Err(format!("dependency #{dep_id} not found"));
                }
            }
        }
        Ok((pending_after, pending_after_any))
    }

    fn notify_dependents_of_terminal(&mut self, finished_id: JobId, final_state: JobState) {
        for w in &mut self.queue {
            w.pending_after_any.remove(&finished_id);
            if w.pending_after.remove(&finished_id) && final_state != JobState::Completed {
                let reason = match final_state {
                    JobState::Failed => format!("dependency #{finished_id} failed"),
                    _ => format!("dependency #{finished_id} was cancelled"),
                };
                if w.dep_failed_reason.is_none() {
                    w.dep_failed_reason = Some(reason);
                }
            }
        }
    }

    /// Validate and enqueue a job, then attempt immediate dispatch.
    pub fn enqueue(
        &mut self,
        mut spec: EnqueueSpec,
        tx: Option<SyncSender<GrantEvent>>,
    ) -> Result<EnqueueResult, String> {
        if self.shutting_down || crate::sys::shutdown_signal_received() {
            return Err("daemon is shutting down".to_string());
        }
        if matches!(spec.mode, Mode::Exclusive { cpus: Some(0) }) {
            return Err("--cpus 0 cannot be combined with --exclusive".to_string());
        }
        self.touch();

        if spec.mem_mb > 0
            && let Some(max_mem) = self.max_mem_mb
            && spec.mem_mb > max_mem
        {
            return Err(format!(
                "requested memory {} exceeds host max_mem {}",
                format_mem_mb(spec.mem_mb),
                format_mem_mb_exact(max_mem)
            ));
        }

        spec.locks.sort();
        spec.locks.dedup();
        spec.after.sort_unstable();
        spec.after.dedup();
        spec.after_any.sort_unstable();
        spec.after_any.dedup();

        let effective_cpus = self.effective_cpus_for(spec.mode);

        let (pending_after, pending_after_any) =
            self.resolve_initial_deps(&spec.after, &spec.after_any)?;

        let id = self.next_id;

        let summary = JobSummary {
            id,
            mode: spec.mode,
            effective_cpus,
            assigned_cpus: Vec::new(),
            mem_mb: spec.mem_mb,
            locks: spec.locks,
            after: spec.after,
            after_any: spec.after_any,
            priority: spec.priority,
            origin: spec.origin,
            state: JobState::Queued,
            label: spec.label,
            cwd: spec.cwd,
            cmd: spec.cmd,
            pid: spec.pid,
            pid_start_time: None,
            submitted_at: now_unix_secs(),
            started_at: None,
            finished_at: None,
            exit_code: None,
            cancel_reason: None,
            waiting_on: None,
            cancelling: false,
        };

        let waiter = WaitingJob {
            summary,
            client_start_time: spec.client_start_time,
            pending_after,
            pending_after_any,
            dep_failed_reason: None,
            time_limit_secs: spec.time_limit_secs,
            tx,
        };

        let insert_idx = self
            .queue
            .iter()
            .position(|w| w.summary.priority < waiter.summary.priority)
            .unwrap_or(self.queue.len());

        self.next_id += 1;

        self.queue.insert(insert_idx, waiter);
        self.bump_seq();

        let mut effects = self.dispatch();
        effects.next_id = Some(self.next_id);

        if self.running.contains_key(&id) {
            Ok(EnqueueResult {
                job_id: id,
                granted_now: true,
                position: None,
                waiting_on: None,
                effects,
            })
        } else {
            let pos = self.queue.iter().position(|w| w.summary.id == id);
            let blocker = pos.and_then(|idx| {
                if self.queue[idx].summary.origin == JobOrigin::Managed {
                    effects
                        .persist_summaries
                        .push(self.queue[idx].summary.clone());
                }
                self.describe_blocker_for(idx)
            });
            Ok(EnqueueResult {
                job_id: id,
                granted_now: false,
                position: pos.map(|i| i + 1),
                waiting_on: blocker,
                effects,
            })
        }
    }

    fn describe_blocker_for(&self, target_idx: usize) -> Option<String> {
        self.describe_blockers_up_to(Some(target_idx))
            .pop()
            .flatten()
    }

    fn describe_all_blockers(&self) -> Vec<Option<String>> {
        self.describe_blockers_up_to(None)
    }

    /// Compute queued blocker reasons in a single linear pass using the exact same `QueueFrontier`
    /// barrier rules as `dispatch()`. When `stop_at` is `Some(idx)`, returns a 1-element vec for
    /// `idx` without scanning past it.
    fn describe_blockers_up_to(&self, stop_at: Option<usize>) -> Vec<Option<String>> {
        let limit = stop_at.map_or(self.queue.len(), |idx| (idx + 1).min(self.queue.len()));
        let mut out = if stop_at.is_some() {
            Vec::with_capacity(1)
        } else {
            Vec::with_capacity(limit)
        };
        let shared_used = self.shared_used_cpus();
        let used_mem = self.used_mem_mb();
        let running_len = self.running.len();
        let mut first_ready_exclusive: Option<JobId> = None;
        let mut queued_locks: BTreeMap<String, (usize, JobId)> = BTreeMap::new();
        let mut frontier = QueueFrontier::default();
        let mut hit_exclusive_barrier = false;

        for (idx, w) in self.queue.iter().enumerate().take(limit) {
            let ready = w.pending_after.is_empty() && w.pending_after_any.is_empty();
            if ready && w.summary.mode.is_exclusive() && first_ready_exclusive.is_none() {
                first_ready_exclusive = Some(w.summary.id);
            }

            let want_result = stop_at.is_none_or(|t| idx == t);

            if want_result {
                let reason = if let Some(&dep) = w
                    .pending_after
                    .iter()
                    .next()
                    .or_else(|| w.pending_after_any.iter().next())
                {
                    Some(format!("dependency #{dep}"))
                } else if let Some((lock, holder)) = w
                    .summary
                    .locks
                    .iter()
                    .find_map(|l| self.held_locks.get(l).map(|h| (l, h)))
                {
                    Some(format!("lock '{lock}' held by #{holder}"))
                } else if !w.summary.mode.is_exclusive()
                    && w.summary.mem_mb > 0
                    && let Some(max_mem) = self.max_mem_mb
                    && used_mem.saturating_add(w.summary.mem_mb) > max_mem
                {
                    Some(format!(
                        "memory {}/{} in use",
                        format_mem_mb(used_mem),
                        format_mem_mb(max_mem)
                    ))
                } else if self.paused {
                    Some("scheduler is paused".to_string())
                } else if let Some(ex_id) = self.exclusive_active
                    && let Some(job) = self.running.get(&ex_id)
                {
                    Some(format!(
                        "#{ex_id} exclusive: {}",
                        truncate_label(&job.summary.label, 48)
                    ))
                } else if let Some(ex_id) = first_ready_exclusive
                    && running_len > 0
                {
                    Some(format!(
                        "draining {running_len} active job(s) for #{ex_id} exclusive"
                    ))
                } else if let Some((_, lock, q_id)) = w
                    .summary
                    .locks
                    .iter()
                    .filter_map(|l| {
                        queued_locks
                            .get(l)
                            .map(|&(q_idx, q_id)| (q_idx, l.as_str(), q_id))
                    })
                    .min_by_key(|&(q_idx, _, _)| q_idx)
                {
                    Some(format!("lock '{lock}' queued ahead by #{q_id}"))
                } else if w.summary.mem_mb > 0
                    && let Some(max_mem) = self.max_mem_mb
                    && frontier.mem_short
                {
                    Some(format!(
                        "memory {}/{} in use",
                        format_mem_mb(used_mem),
                        format_mem_mb(max_mem)
                    ))
                } else if running_len > 0 && shared_used > 0 {
                    Some(format!(
                        "{shared_used}/{} CPUs in use ({running_len} running)",
                        self.max_cpus
                    ))
                } else if frontier.mem_short
                    && let Some(max_mem) = self.max_mem_mb
                {
                    Some(format!(
                        "memory {}/{} in use",
                        format_mem_mb(used_mem),
                        format_mem_mb(max_mem)
                    ))
                } else {
                    None
                };
                out.push(reason);
                if stop_at == Some(idx) {
                    break;
                }
            }

            if !ready {
                continue;
            }
            for lock in &w.summary.locks {
                queued_locks
                    .entry(lock.clone())
                    .or_insert((idx, w.summary.id));
            }
            if hit_exclusive_barrier {
                continue;
            }
            if w.summary.mode.is_exclusive() {
                hit_exclusive_barrier = true;
                continue;
            }
            if frontier.lock_blocked(&self.held_locks, &w.summary.locks) {
                frontier.record_locks(&w.summary.locks);
                continue;
            }
            let _ =
                frontier.try_admit_shared(w, shared_used, used_mem, self.max_cpus, self.max_mem_mb);
        }

        out
    }

    fn prune_failed_dependencies(&mut self, effects: &mut SideEffects) {
        loop {
            let failed_idx = self
                .queue
                .iter()
                .position(|w| w.dep_failed_reason.is_some());
            let Some(idx) = failed_idx else {
                break;
            };
            let mut waiter = self.queue.remove(idx).unwrap();
            let id = waiter.summary.id;
            let reason = waiter
                .dep_failed_reason
                .take()
                .unwrap_or_else(|| "dependency failed".to_string());
            if let Some(tx) = waiter.tx {
                effects.notifications.push(PendingNotification {
                    job_id: id,
                    tx,
                    event: GrantEvent::Cancelled {
                        reason: reason.clone(),
                    },
                });
            } else {
                effects.cancelled_managed_ids.push(id);
            }
            waiter.summary.state = JobState::Cancelled;
            waiter.summary.finished_at = Some(now_unix_secs());
            waiter.summary.cancel_reason = Some(reason);
            self.push_recent(waiter.summary, effects);
            self.notify_dependents_of_terminal(id, JobState::Cancelled);
        }
    }

    fn start_queued_job(&mut self, idx: usize, is_exclusive: bool, effects: &mut SideEffects) {
        let mut waiter = self.queue.remove(idx).unwrap();
        waiter.summary.state = JobState::Running;
        waiter.summary.started_at = Some(now_unix_secs());
        let id = waiter.summary.id;
        let effective_cpus = waiter.summary.effective_cpus;
        let explicit_cpu_cap = self.has_explicit_cpu_cap(waiter.summary.mode);
        let assigned_cpus = if self.cpu_pool.is_empty() {
            Vec::new()
        } else if effective_cpus == 0 {
            // Explicitly unrationed jobs (`-c 0` / `default_cpus: 0`) get the whole pool
            // without marking CPUs in use.
            self.cpu_pool.cpus().to_vec()
        } else {
            self.cpu_pool.allocate(effective_cpus as usize)
        };
        waiter.summary.assigned_cpus = assigned_cpus.clone();

        for lock in &waiter.summary.locks {
            self.held_locks.insert(lock.clone(), id);
        }
        if is_exclusive {
            self.exclusive_active = Some(id);
        }
        if waiter.summary.origin == JobOrigin::Managed {
            effects.persist_summaries.push(waiter.summary.clone());
        }
        let (client_pid, client_start_time) = if waiter.summary.origin == JobOrigin::Lease {
            (waiter.summary.pid, waiter.client_start_time)
        } else {
            (None, None)
        };
        let deadline = waiter.time_limit_secs.and_then(|s| {
            Instant::now()
                .checked_add(Duration::from_secs(s))
                .map(|dl| (s, dl))
        });
        self.running.insert(
            id,
            RunningJob {
                summary: waiter.summary,
                client_pid,
                client_start_time,
                child_pgid: None,
                child_sid: None,
                deadline,
                cancel_reason: None,
                root_exited: false,
                teardown: TeardownState::None,
            },
        );
        let qos = if is_exclusive {
            ResolvedQos::None
        } else {
            self.shared_qos
        };
        if let Some(tx) = waiter.tx {
            effects.notifications.push(PendingNotification {
                job_id: id,
                tx,
                event: GrantEvent::Granted {
                    effective_cpus,
                    assigned_cpus,
                    qos,
                    explicit_cpu_cap,
                },
            });
        } else {
            effects.managed_grants.push(ManagedGrant {
                job_id: id,
                effective_cpus,
                assigned_cpus,
                qos,
                explicit_cpu_cap,
            });
        }
        self.bump_seq();
        self.touch();
    }

    fn dispatch(&mut self) -> SideEffects {
        let mut effects = SideEffects::default();
        self.prune_failed_dependencies(&mut effects);

        if self.paused
            || self.shutting_down
            || crate::sys::shutdown_signal_received()
            || self.exclusive_active.is_some()
        {
            return effects;
        }

        let mut frontier = QueueFrontier::default();

        let mut idx = 0;
        while idx < self.queue.len() {
            if !self.queue[idx].pending_after.is_empty()
                || !self.queue[idx].pending_after_any.is_empty()
            {
                idx += 1;
                continue;
            }

            if self.queue[idx].summary.mode.is_exclusive() {
                let locks_conflict =
                    frontier.lock_blocked(&self.held_locks, &self.queue[idx].summary.locks);
                let can_start = self.running.is_empty()
                    && !frontier.cpu_barrier
                    && !frontier.mem_barrier
                    && !locks_conflict;
                if !can_start {
                    // Exclusive barrier: stop scanning so later jobs cannot starve it.
                    break;
                }
                self.start_queued_job(idx, true, &mut effects);
                break;
            }

            if frontier.lock_blocked(&self.held_locks, &self.queue[idx].summary.locks) {
                frontier.record_locks(&self.queue[idx].summary.locks);
                idx += 1;
                continue;
            }

            let admitted = frontier.try_admit_shared(
                &self.queue[idx],
                self.shared_used_cpus(),
                self.used_mem_mb(),
                self.max_cpus,
                self.max_mem_mb,
            );
            if !admitted {
                idx += 1;
                continue;
            }

            self.start_queued_job(idx, false, &mut effects);
            // Keep scanning at `idx` (element shifted left after remove).
        }

        effects
    }

    /// Record the child PGID, start time, and session ID for a running job (ignoring duplicate
    /// registrations). Already-cancelled jobs that haven't been handed to a client teardown start
    /// daemon teardown immediately.
    pub fn register_child_pgid(
        &mut self,
        job_id: JobId,
        pid: u32,
        pid_start_time: Option<u64>,
        child_sid: Option<u32>,
    ) -> SideEffects {
        let mut effects = SideEffects::default();
        let start_teardown = {
            let Some(job) = self.running.get_mut(&job_id) else {
                return effects;
            };
            if job.child_pgid.is_some() || job.root_exited {
                return effects;
            }
            job.child_pgid = Some(pid);
            job.child_sid = child_sid;
            job.summary.pid = Some(pid);
            job.summary.pid_start_time = pid_start_time;
            if job.summary.origin == JobOrigin::Managed {
                effects.persist_summaries.push(job.summary.clone());
            }
            job.cancel_reason.is_some() && job.teardown == TeardownState::None
        };
        self.state_seq = self.state_seq.wrapping_add(1);
        if start_teardown && let Some(target) = self.start_daemon_teardown(job_id) {
            effects.kill_targets.push(target);
        }
        effects
    }

    pub fn finish(
        &mut self,
        job_id: JobId,
        exit_code: Option<i32>,
        cancel_reason: Option<&str>,
    ) -> (bool, Option<String>, SideEffects) {
        self.touch();
        let mut effects = SideEffects::default();

        if let Some(mut running) = self.running.remove(&job_id) {
            let reason = running
                .cancel_reason
                .or_else(|| cancel_reason.map(str::to_string));
            for lock in &running.summary.locks {
                if self.held_locks.get(lock) == Some(&job_id) {
                    self.held_locks.remove(lock);
                }
            }

            if self.exclusive_active == Some(job_id) {
                self.exclusive_active = None;
            }
            if running.summary.effective_cpus > 0 {
                self.cpu_pool.release(&running.summary.assigned_cpus);
            }

            let final_state = if reason.is_some() {
                JobState::Cancelled
            } else if exit_code == Some(0) {
                JobState::Completed
            } else {
                JobState::Failed
            };
            running.summary.finished_at = Some(now_unix_secs());
            running.summary.exit_code = exit_code;
            running.summary.state = final_state;
            running.summary.cancel_reason = reason.clone();
            self.push_recent(running.summary, &mut effects);
            self.notify_dependents_of_terminal(job_id, final_state);
            self.bump_seq();
            effects.extend(self.dispatch());
            return (true, reason, effects);
        }

        if let Some(idx) = self.queue.iter().position(|w| w.summary.id == job_id) {
            let mut waiter = self.queue.remove(idx).unwrap();
            let reason = cancel_reason.map(str::to_string);
            if waiter.tx.is_none() {
                effects.cancelled_managed_ids.push(job_id);
            }
            waiter.summary.finished_at = Some(now_unix_secs());
            waiter.summary.exit_code = exit_code;
            waiter.summary.state = JobState::Cancelled;
            waiter.summary.cancel_reason = reason.clone();
            self.push_recent(waiter.summary, &mut effects);
            self.notify_dependents_of_terminal(job_id, JobState::Cancelled);
            self.bump_seq();
            effects.extend(self.dispatch());
            return (true, reason, effects);
        }

        (false, None, effects)
    }

    pub fn cancel(&mut self, job_id: JobId, reason: &str) -> CancelOutcome {
        self.touch();

        if let Some(idx) = self.queue.iter().position(|w| w.summary.id == job_id) {
            let mut waiter = self.queue.remove(idx).unwrap();
            let mut effects = SideEffects::default();
            if let Some(tx) = waiter.tx {
                effects.notifications.push(PendingNotification {
                    job_id,
                    tx,
                    event: GrantEvent::Cancelled {
                        reason: reason.to_string(),
                    },
                });
            } else {
                effects.cancelled_managed_ids.push(job_id);
            }
            waiter.summary.state = JobState::Cancelled;
            waiter.summary.finished_at = Some(now_unix_secs());
            waiter.summary.cancel_reason = Some(reason.to_string());
            self.push_recent(waiter.summary, &mut effects);
            self.notify_dependents_of_terminal(job_id, JobState::Cancelled);
            self.bump_seq();
            effects.extend(self.dispatch());
            return CancelOutcome {
                found: true,
                message: format!("cancelled queued job #{job_id}"),
                effects,
            };
        }

        if let Some(running) = self.running.get_mut(&job_id) {
            // Root already exited normally and is being reaped by the worker.
            if running.root_exited && running.teardown != TeardownState::DaemonInProgress {
                return CancelOutcome {
                    found: false,
                    message: format!("job #{job_id} already finished"),
                    effects: SideEffects::default(),
                };
            }
            let first_cancel = running.cancel_reason.is_none();
            running
                .cancel_reason
                .get_or_insert_with(|| reason.to_string());
            let mut effects = SideEffects::default();
            let origin = running.summary.origin;
            let child_pgid = running.child_pgid;
            let wake_pid = running.client_pid.zip(running.client_start_time);
            // When a verified child PGID is registered (managed or same-PID-ns foreground lease),
            // the daemon owns teardown as the single killer and wakes any stopped lease client.
            if let Some(pgid) = child_pgid {
                if let Some(target) = self.start_daemon_teardown(job_id) {
                    effects.kill_targets.push(target);
                    return CancelOutcome {
                        found: true,
                        message: format!("sending SIGTERM to running job #{job_id} (pgid {pgid})"),
                        effects,
                    };
                }
                if origin == JobOrigin::Lease
                    && let Some((cpid, cstart)) = wake_pid
                {
                    effects.wake_pids.push((cpid, cstart));
                }
                return CancelOutcome {
                    found: true,
                    message: format!("job #{job_id} is already cancelling (pgid {pgid})"),
                    effects,
                };
            }
            // No verified child PGID (cross-PID-ns lease or cancel before RegisterPid): notify
            // the client once over its lease socket so it tears down locally.
            if origin == JobOrigin::Lease {
                if running.teardown == TeardownState::None {
                    running.teardown = TeardownState::ClientOwned;
                    effects.cancel_lease_ids.push((job_id, reason.to_string()));
                }
                if let Some((cpid, cstart)) = wake_pid {
                    effects.wake_pids.push((cpid, cstart));
                }
                return CancelOutcome {
                    found: true,
                    message: if first_cancel {
                        format!("cancelling foreground job #{job_id}")
                    } else {
                        format!("job #{job_id} is already cancelling")
                    },
                    effects,
                };
            }
            return CancelOutcome {
                found: true,
                message: format!("marked job #{job_id} for immediate cancellation before spawn"),
                effects,
            };
        }

        if let Some(finished) = self.recent.iter().find(|h| h.id == job_id) {
            return CancelOutcome {
                found: false,
                message: format!(
                    "job #{job_id} already finished ({})",
                    finished.state.as_str()
                ),
                effects: SideEffects::default(),
            };
        }

        CancelOutcome {
            found: false,
            message: format!("job #{job_id} not found in active or queued jobs"),
            effects: SideEffects::default(),
        }
    }

    /// Cancel any running jobs whose runtime limit has expired.
    pub fn cancel_expired(&mut self) -> SideEffects {
        let now = Instant::now();
        let expired: Vec<(JobId, u64)> = self
            .running
            .iter()
            .filter_map(|(&id, job)| {
                let (secs, dl) = job.deadline?;
                (now >= dl && job.cancel_reason.is_none()).then_some((id, secs))
            })
            .collect();
        let mut effects = SideEffects::default();
        for (id, secs) in expired {
            let outcome = self.cancel(id, &format!("exceeded time limit of {secs}s"));
            effects.extend(outcome.effects);
        }
        effects
    }

    pub fn pause(&mut self) -> String {
        self.touch();
        self.paused = true;
        self.bump_seq();
        "scheduler paused (new jobs will wait)".to_string()
    }

    pub fn resume(&mut self) -> (String, SideEffects) {
        self.touch();
        self.paused = false;
        self.bump_seq();
        let effects = self.dispatch();
        ("scheduler resumed".to_string(), effects)
    }

    fn reset_max_cpus(&self) -> u32 {
        default_budget_cpus(&self.hardware, self.cpu_pool.len(), self.env_max_cpus)
    }

    fn reset_max_mem_mb(&self) -> Option<u64> {
        self.env_max_mem_mb.or(self.hardware.total_mem_mb)
    }

    pub fn format_budget_summary(&mut self) -> String {
        self.touch();
        format!(
            "budget: max_cpus={}, max_mem={}",
            self.max_cpus,
            self.max_mem_mb
                .map(format_mem_mb_exact)
                .unwrap_or_else(|| "none".into()),
        )
    }

    fn budget_cpu_ceiling(&self) -> u32 {
        if !self.cpu_pool.is_empty() {
            self.cpu_pool.len() as u32
        } else {
            self.hardware
                .total_cpus
                .max(self.max_cpus)
                .max(self.env_max_cpus.unwrap_or(0))
                .max(1)
        }
    }

    /// Validate a budget request and compute the clamped values to persist to `config.json`.
    /// Returns `Ok(None)` for a read-only budget query.
    pub fn plan_set_budget(
        &self,
        max_cpus: Option<u32>,
        max_mem_mb: Option<u64>,
        reset: bool,
    ) -> Result<Option<BudgetPlan>, String> {
        if reset && (max_cpus.is_some() || max_mem_mb.is_some()) {
            return Err("--reset cannot be combined with --cpus or --mem".to_string());
        }
        if !reset && max_cpus.is_none() && max_mem_mb.is_none() {
            return Ok(None);
        }
        if max_cpus == Some(0) {
            return Err("max_cpus must be >= 1".to_string());
        }

        let target_mem = if reset {
            self.reset_max_mem_mb()
        } else {
            max_mem_mb
        };

        // Validate memory downgrade up front so no queued job can deadlock on an impossible requirement.
        if let Some(m) = target_mem {
            if m == 0 {
                return Err("max_mem must be > 0".to_string());
            }
            if let Some(bad) = self.queue.iter().find(|w| w.summary.mem_mb > m) {
                return Err(format!(
                    "cannot lower max_mem to {}: queued job #{} requires {} (cancel #{} first)",
                    format_mem_mb_exact(m),
                    bad.summary.id,
                    format_mem_mb(bad.summary.mem_mb),
                    bad.summary.id
                ));
            }
        }

        if reset {
            return Ok(Some(BudgetPlan {
                persist_cpus: None,
                persist_mem_mb: None,
                reset: true,
            }));
        }

        let ceiling = self.budget_cpu_ceiling();
        let persist_cpus = max_cpus.map(|c| c.min(ceiling).max(1));
        Ok(Some(BudgetPlan {
            persist_cpus,
            persist_mem_mb: max_mem_mb,
            reset: false,
        }))
    }

    pub fn set_budget(
        &mut self,
        max_cpus: Option<u32>,
        max_mem_mb: Option<u64>,
        reset: bool,
    ) -> Result<(String, SideEffects), String> {
        self.touch();
        let plan = self.plan_set_budget(max_cpus, max_mem_mb, reset)?;
        let Some(plan) = plan else {
            return Ok((self.format_budget_summary(), SideEffects::default()));
        };

        let mut changes = Vec::new();
        if plan.reset {
            self.max_cpus = self.reset_max_cpus();
            self.max_mem_mb = self.reset_max_mem_mb();
        } else {
            if let Some(clamped) = plan.persist_cpus {
                self.max_cpus = clamped;
                changes.push(format!("max_cpus={clamped}"));
            }
            if let Some(m) = plan.persist_mem_mb {
                self.max_mem_mb = Some(m);
                changes.push(format!("max_mem={}", format_mem_mb_exact(m)));
            }
        }

        // Recompute queued jobs' effective_cpus so lowering max_cpus never wedges the queue.
        let recomputed: Vec<u32> = self
            .queue
            .iter()
            .map(|w| self.effective_cpus_for(w.summary.mode))
            .collect();
        for (w, eff) in self.queue.iter_mut().zip(recomputed) {
            w.summary.effective_cpus = eff;
        }

        self.bump_seq();
        let effects = self.dispatch();
        let summary = if plan.reset {
            format!(
                "reset budget: max_cpus={}, max_mem={}",
                self.max_cpus,
                self.max_mem_mb
                    .map(format_mem_mb_exact)
                    .unwrap_or_else(|| "none".into()),
            )
        } else {
            format!("updated budget: {}", changes.join(", "))
        };
        Ok((summary, effects))
    }

    pub fn clean_history(&mut self) -> (usize, BTreeSet<JobId>, JobId) {
        self.touch();
        let before = self.recent.len();
        self.recent.retain(|h| self.pinned_jobs.contains_key(&h.id));
        let cleared = before - self.recent.len();
        let mut keep = BTreeSet::new();
        for &id in self.running.keys() {
            keep.insert(id);
        }
        for w in &self.queue {
            keep.insert(w.summary.id);
        }
        for &id in self.pinned_jobs.keys() {
            keep.insert(id);
        }
        (cleared, keep, self.next_id)
    }

    pub fn find_job(&self, job_id: JobId) -> Option<JobSummary> {
        if let Some(r) = self.running.get(&job_id) {
            return Some(r.summary.clone());
        }
        if let Some(w) = self.queue.iter().find(|w| w.summary.id == job_id) {
            return Some(w.summary.clone());
        }
        self.recent.iter().find(|h| h.id == job_id).cloned()
    }

    pub fn snapshot(&self, daemon_pid: u32) -> StatusSnapshot {
        let cpu_pool = if !self.cpu_pool.is_empty() {
            Some(cpuset::format_cpulist(self.cpu_pool.cpus()))
        } else {
            None
        };
        let used_cpus = if self.exclusive_active.is_some() {
            self.max_cpus
        } else {
            self.shared_used_cpus()
        };
        let blockers = self.describe_all_blockers();
        StatusSnapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            daemon_pid,
            hostname: self.hostname.clone(),
            home: Some(crate::config::home_dir().display().to_string()),
            allow_submit: self.allow_submit,
            paused: self.paused,
            uptime_secs: self.started_at.elapsed().as_secs(),
            idle_secs: self.idle_secs,
            max_cpus: self.max_cpus,
            default_cpus: self.default_cpus,
            used_cpus,
            max_mem_mb: self.max_mem_mb,
            used_mem_mb: self.used_mem_mb(),
            cpu_pool,
            held_locks: self
                .held_locks
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect(),
            exclusive_active: self.exclusive_active,
            shared_qos: self.shared_qos,
            hardware: self.hardware.clone(),
            running: self
                .running
                .values()
                .map(|r| {
                    let mut s = r.summary.clone();
                    s.cancelling = r.cancel_reason.is_some();
                    s
                })
                .collect(),
            queued: self
                .queue
                .iter()
                .zip(blockers)
                .map(|(w, waiting_on)| {
                    let mut s = w.summary.clone();
                    s.waiting_on = waiting_on;
                    s
                })
                .collect(),
            recent: self.recent.iter().cloned().collect(),
        }
    }

    fn push_recent(&mut self, summary: JobSummary, effects: &mut SideEffects) {
        let origin = summary.origin;
        if origin == JobOrigin::Managed {
            effects.persist_summaries.push(summary.clone());
        }
        self.recent.push_front(summary);
        self.evict_excess_recent(origin, &mut effects.evicted_log_ids);
    }

    fn evict_excess_recent(&mut self, origin: JobOrigin, evicted_log_ids: &mut Vec<JobId>) {
        while self.recent.iter().filter(|h| h.origin == origin).count() > MAX_HISTORY {
            let Some(idx) = self
                .recent
                .iter()
                .rposition(|h| h.origin == origin && !self.pinned_jobs.contains_key(&h.id))
            else {
                break;
            };
            if let Some(old) = self.recent.remove(idx)
                && old.origin == JobOrigin::Managed
            {
                evicted_log_ids.push(old.id);
            }
        }
    }
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn deliver(effects: SideEffects) -> SideEffects {
        for n in &effects.notifications {
            let _ = n.tx.send(n.event.clone());
        }
        effects
    }

    fn mac_hw() -> HardwareInfo {
        HardwareInfo {
            os: "macos".into(),
            arch: "aarch64".into(),
            total_cpus: 18,
            perflevel0_name: Some("Super".into()),
            perflevel0_cpus: Some(6),
            perflevel1_name: Some("Performance".into()),
            perflevel1_cpus: Some(12),
            numa_nodes: None,
            allowed_cpus_list: None,
            total_mem_mb: Some(65536),
        }
    }

    fn linux_256_hw() -> HardwareInfo {
        HardwareInfo {
            os: "linux".into(),
            arch: "x86_64".into(),
            total_cpus: 256,
            perflevel0_name: None,
            perflevel0_cpus: None,
            perflevel1_name: None,
            perflevel1_cpus: None,
            numa_nodes: Some(2),
            allowed_cpus_list: Some("0-255".into()),
            total_mem_mb: Some(524288),
        }
    }

    fn mac_scheduler(max_cpus: u32) -> Scheduler {
        Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus,
            env_max_cpus: None,
            default_cpus: None,
            max_mem_mb: Some(32768),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::new(Vec::new()),
            shared_qos: ResolvedQos::Utility,
            hardware: mac_hw(),
            hostname: "mac".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        })
    }

    fn enq(
        s: &mut Scheduler,
        spec: EnqueueSpec,
        tx: mpsc::SyncSender<GrantEvent>,
    ) -> EnqueueResult {
        s.enqueue(spec, Some(tx)).unwrap()
    }

    fn make_spec(mode: Mode, label: &str) -> EnqueueSpec {
        EnqueueSpec {
            mode,
            priority: 0,
            origin: JobOrigin::Lease,
            label: label.into(),
            cwd: "/tmp".into(),
            cmd: label.into(),
            pid: Some(100),
            client_start_time: None,
            mem_mb: 0,
            locks: Vec::new(),
            after: Vec::new(),
            after_any: Vec::new(),
            time_limit_secs: None,
        }
    }

    #[test]
    fn shared_jobs_pack_up_to_max_cpus() {
        let mut s = mac_scheduler(12);
        let (tx1, rx1) = mpsc::sync_channel(1);
        let (tx2, rx2) = mpsc::sync_channel(1);
        let (tx3, rx3) = mpsc::sync_channel(1);
        let (tx4, rx4) = mpsc::sync_channel(1);

        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(4) }, "b1"), tx1);
        deliver(r1.effects);
        let r2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(4) }, "b2"), tx2);
        deliver(r2.effects);
        let r3 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(4) }, "b3"), tx3);
        deliver(r3.effects);
        let r4 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(4) }, "b4"), tx4);
        deliver(r4.effects);

        assert!(r1.granted_now && r2.granted_now && r3.granted_now);
        assert!(!r4.granted_now);
        assert!(rx1.try_recv().is_ok());
        assert!(rx2.try_recv().is_ok());
        assert!(rx3.try_recv().is_ok());
        assert!(rx4.try_recv().is_err());

        let (ok, _, eff) = s.finish(r1.job_id, Some(0), None);
        assert!(ok);
        deliver(eff);
        assert!(rx4.try_recv().is_ok());
        s.finish(r2.job_id, Some(0), None);
        s.finish(r3.job_id, Some(0), None);
        s.finish(r4.job_id, Some(0), None);
        assert!(!s.is_busy());
    }

    #[test]
    fn clean_and_history_eviction_do_not_cancel_satisfied_deps() {
        let mut s = mac_scheduler(8);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, rx3) = mpsc::sync_channel(1);

        let r1 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(4) }, "done"),
            tx1,
        );
        let r2 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(4) }, "slow"),
            tx2,
        );
        s.finish(r1.job_id, Some(0), None);

        // Job 3 depends on both #1 (already completed) and #2 (still running).
        let mut sp3 = make_spec(Mode::Shared { cpus: Some(4) }, "after_both");
        sp3.after = vec![r1.job_id, r2.job_id];
        let r3 = enq(&mut s, sp3, tx3);
        assert!(!r3.granted_now);

        // `ration clean` wipes `recent`, removing #1 from history.
        s.clean_history();

        // Finishing #2 must still grant #3 rather than cancelling it for a missing #1.
        let (_, _, eff) = s.finish(r2.job_id, Some(0), None);
        deliver(eff);
        assert!(matches!(rx3.try_recv(), Ok(GrantEvent::Granted { .. })));
    }

    #[test]
    fn lowering_budget_recomputes_queued_effective_cpus_without_deadlock() {
        let mut s = mac_scheduler(8);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, rx2) = mpsc::sync_channel(1);

        let r1 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(8) }, "first"),
            tx1,
        );
        let r2 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(8) }, "second"),
            tx2,
        );
        assert!(r1.granted_now && !r2.granted_now);

        // Lower max_cpus from 8 -> 4 while r2 (requested 8) is queued.
        s.set_budget(Some(4), None, false).unwrap();

        // Finishing r1 must grant r2 clamped to 4 CPUs instead of deadlocking.
        let (_, _, eff) = s.finish(r1.job_id, Some(0), None);
        deliver(eff);
        assert!(matches!(
            rx2.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 4,
                ..
            })
        ));
    }

    #[test]
    fn pinning_requires_cpu_pool_and_budget_clamps_to_pool() {
        let mut unpinned = Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus: 12,
            env_max_cpus: None,
            default_cpus: None,
            max_mem_mb: Some(262144),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::new(Vec::new()),
            shared_qos: ResolvedQos::Nice,
            hardware: linux_256_hw(),
            hostname: "bigbox".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        });

        let (tx1, rx1) = mpsc::sync_channel(1);
        let r1 = unpinned
            .enqueue(make_spec(Mode::Shared { cpus: Some(4) }, "s"), Some(tx1))
            .unwrap();
        deliver(r1.effects);
        assert!(matches!(
            rx1.try_recv(),
            Ok(GrantEvent::Granted { assigned_cpus, .. }) if assigned_cpus.is_empty()
        ));
        unpinned.finish(r1.job_id, Some(0), None);

        let (tx2, rx2) = mpsc::sync_channel(1);
        let r2 = unpinned
            .enqueue(
                make_spec(Mode::Exclusive { cpus: Some(8) }, "ex"),
                Some(tx2),
            )
            .unwrap();
        deliver(r2.effects);
        assert!(matches!(
            rx2.try_recv(),
            Ok(GrantEvent::Granted { assigned_cpus, .. }) if assigned_cpus.is_empty()
        ));
        unpinned.finish(r2.job_id, Some(0), None);

        unpinned.set_budget(Some(32), None, false).unwrap();
        assert_eq!(unpinned.snapshot(1).max_cpus, 32);
        assert_eq!(unpinned.snapshot(1).cpu_pool, None);

        let mut pooled = Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus: 4,
            env_max_cpus: None,
            default_cpus: None,
            max_mem_mb: Some(262144),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::new((0..8).collect()),
            shared_qos: ResolvedQos::Nice,
            hardware: linux_256_hw(),
            hostname: "bigbox".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        });
        pooled.set_budget(Some(32), None, false).unwrap();
        assert_eq!(pooled.snapshot(1).max_cpus, 8);
        assert_eq!(pooled.snapshot(1).cpu_pool.as_deref(), Some("0-7"));
    }

    #[test]
    fn mem_blocked_job_reserves_its_locks_from_later_zero_mem_job() {
        let mut s = mac_scheduler(12); // max_mem = 32768
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, rx2) = mpsc::sync_channel(1);
        let (tx3, rx3) = mpsc::sync_channel(1);

        let mut sp1 = make_spec(Mode::Shared { cpus: Some(4) }, "holder");
        sp1.mem_mb = 28000;
        let r1 = enq(&mut s, sp1, tx1);

        let mut sp2 = make_spec(Mode::Shared { cpus: Some(4) }, "mem_and_gpu");
        sp2.mem_mb = 16000;
        sp2.locks = vec!["gpu0".into()];
        let _r2 = enq(&mut s, sp2, tx2);

        // Zero-mem job wanting `gpu0` must not jump ahead of sp2 to steal `gpu0`.
        let mut sp3 = make_spec(Mode::Shared { cpus: Some(4) }, "gpu_thief");
        sp3.locks = vec!["gpu0".into()];
        let r3 = enq(&mut s, sp3, tx3);
        assert!(!r3.granted_now);
        assert!(rx3.try_recv().is_err());

        let (_, _, eff) = s.finish(r1.job_id, Some(0), None);
        deliver(eff);
        assert!(rx2.try_recv().is_ok());
        assert!(rx3.try_recv().is_err());
    }

    #[test]
    fn cpu_and_mem_blocked_job_reserves_both_resources() {
        let make_sched = || {
            Scheduler::new(SchedulerConfig {
                initial_next_id: 1,
                max_cpus: 1,
                env_max_cpus: None,
                default_cpus: None,
                max_mem_mb: Some(1024),
                env_max_mem_mb: None,
                cpu_pool: CpuPool::new(Vec::new()),
                shared_qos: ResolvedQos::Utility,
                hardware: mac_hw(),
                hostname: "mac".into(),
                idle_secs: 600,
                allow_submit: true,
                disable_auto_exit: false,
            })
        };

        // CPU frees first while memory stays full: later CPU-only job must not overtake `both`.
        let mut s = make_sched();
        let (tx_c, _rx_c) = mpsc::sync_channel(1);
        let (tx_m, _rx_m) = mpsc::sync_channel(1);
        let (tx_both, rx_both) = mpsc::sync_channel(1);
        let (tx_c2, rx_c2) = mpsc::sync_channel(1);
        let (tx_m2, rx_m2) = mpsc::sync_channel(1);
        let (tx_free, rx_free) = mpsc::sync_channel(1);

        let r_c = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(1) }, "cpu"),
            tx_c,
        );
        let mut sp_m = make_spec(Mode::Shared { cpus: Some(0) }, "mem");
        sp_m.mem_mb = 1024;
        let r_m = enq(&mut s, sp_m, tx_m);
        assert!(r_c.granted_now && r_m.granted_now);

        let mut sp_both = make_spec(Mode::Shared { cpus: Some(1) }, "both");
        sp_both.mem_mb = 1024;
        let r_both = enq(&mut s, sp_both, tx_both);
        let r_c2 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(1) }, "cpu2"),
            tx_c2,
        );
        let mut sp_m2 = make_spec(Mode::Shared { cpus: Some(0) }, "mem2");
        sp_m2.mem_mb = 1024;
        let r_m2 = enq(&mut s, sp_m2, tx_m2);
        assert!(!r_both.granted_now && !r_c2.granted_now && !r_m2.granted_now);

        // Explicitly unrationed (`-c 0`), zero-mem jobs still pass both barriers.
        let r_free = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(0) }, "free"),
            tx_free,
        );
        deliver(r_free.effects);
        assert!(r_free.granted_now && rx_free.try_recv().is_ok());
        s.finish(r_free.job_id, Some(0), None);

        let (_, _, eff) = s.finish(r_c.job_id, Some(0), None);
        deliver(eff);
        assert!(rx_both.try_recv().is_err());
        assert!(rx_c2.try_recv().is_err());
        assert!(rx_m2.try_recv().is_err());

        let (_, _, eff) = s.finish(r_m.job_id, Some(0), None);
        deliver(eff);
        assert!(rx_both.try_recv().is_ok());
        assert!(rx_c2.try_recv().is_err());
        assert!(rx_m2.try_recv().is_err());

        // Memory frees first while CPU stays full: later mem-only job must not overtake `both`.
        let mut s = make_sched();
        let (tx_c, _rx_c) = mpsc::sync_channel(1);
        let (tx_m, _rx_m) = mpsc::sync_channel(1);
        let (tx_both, rx_both) = mpsc::sync_channel(1);
        let (tx_m2, rx_m2) = mpsc::sync_channel(1);

        let r_c = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(1) }, "cpu"),
            tx_c,
        );
        let mut sp_m = make_spec(Mode::Shared { cpus: Some(0) }, "mem");
        sp_m.mem_mb = 1024;
        let r_m = enq(&mut s, sp_m, tx_m);

        let mut sp_both = make_spec(Mode::Shared { cpus: Some(1) }, "both");
        sp_both.mem_mb = 1024;
        let _r_both = enq(&mut s, sp_both, tx_both);
        let mut sp_m2 = make_spec(Mode::Shared { cpus: Some(0) }, "mem2");
        sp_m2.mem_mb = 1024;
        let _r_m2 = enq(&mut s, sp_m2, tx_m2);

        let (_, _, eff) = s.finish(r_m.job_id, Some(0), None);
        deliver(eff);
        assert!(rx_both.try_recv().is_err());
        assert!(rx_m2.try_recv().is_err());

        let (_, _, eff) = s.finish(r_c.job_id, Some(0), None);
        deliver(eff);
        assert!(rx_both.try_recv().is_ok());
        assert!(rx_m2.try_recv().is_err());
    }

    #[test]
    fn omitted_shared_cpus_uses_target_daemon_default_cpus() {
        // Without default_cpus, omitted shared CPUs reserve the live max_cpus budget dynamically.
        let mut full_sched = Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus: 64,
            env_max_cpus: None,
            default_cpus: None,
            max_mem_mb: Some(262144),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::new(Vec::new()),
            shared_qos: ResolvedQos::Nice,
            hardware: linux_256_hw(),
            hostname: "bigbox".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        });
        let (tx1, rx1) = mpsc::sync_channel(1);
        let r1 = enq(
            &mut full_sched,
            make_spec(Mode::Shared { cpus: None }, "full_test"),
            tx1,
        );
        deliver(r1.effects);
        assert!(matches!(
            rx1.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 64,
                explicit_cpu_cap: false,
                ..
            })
        ));
        assert_eq!(full_sched.snapshot(1).used_cpus, 64);

        // Second omitted-CPU job queues until the first finishes, and tracks live budget changes.
        let (tx2, rx2) = mpsc::sync_channel(1);
        let r2 = enq(
            &mut full_sched,
            make_spec(Mode::Shared { cpus: None }, "queued_full"),
            tx2,
        );
        assert!(!r2.granted_now);
        let (_, eff) = full_sched.set_budget(Some(16), None, false).unwrap();
        deliver(eff);
        assert_eq!(full_sched.snapshot(1).queued[0].effective_cpus, 16);
        let (_, _, eff) = full_sched.finish(r1.job_id, Some(0), None);
        deliver(eff);
        assert!(matches!(
            rx2.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 16,
                explicit_cpu_cap: false,
                ..
            })
        ));
        // Exclusive with `-c 0` is rejected.
        let (tx_bad, _) = mpsc::sync_channel(1);
        assert!(
            full_sched
                .enqueue(
                    make_spec(Mode::Exclusive { cpus: Some(0) }, "bad"),
                    Some(tx_bad)
                )
                .is_err()
        );

        // With default_cpus = 0, omitted shared CPUs opt out of CPU reservation (0 reserved).
        let mut unrationed = Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus: 64,
            env_max_cpus: None,
            default_cpus: Some(0),
            max_mem_mb: Some(262144),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::new(Vec::new()),
            shared_qos: ResolvedQos::Nice,
            hardware: linux_256_hw(),
            hostname: "bigbox".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        });
        let (tx, rx) = mpsc::sync_channel(1);
        let r = enq(
            &mut unrationed,
            make_spec(Mode::Shared { cpus: None }, "unrationed"),
            tx,
        );
        deliver(r.effects);
        assert!(matches!(
            rx.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 0,
                explicit_cpu_cap: false,
                ..
            })
        ));
        assert_eq!(Mode::Shared { cpus: None }.display_short(0), "-");
        assert_eq!(unrationed.snapshot(1).used_cpus, 0);

        // With default_cpus > startup max_cpus, dynamic clamping follows budget increases,
        // and explicit `-c 0` still overrides default_cpus.
        let mut s = Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus: 4,
            env_max_cpus: None,
            default_cpus: Some(8),
            max_mem_mb: Some(262144),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::new(Vec::new()),
            shared_qos: ResolvedQos::Nice,
            hardware: linux_256_hw(),
            hostname: "bigbox".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        });
        let (tx, rx) = mpsc::sync_channel(1);
        let r = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: None }, "clamped_default"),
            tx,
        );
        deliver(r.effects);
        assert!(matches!(
            rx.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 4,
                explicit_cpu_cap: true,
                ..
            })
        ));
        // Explicit `-c 0` runs immediately alongside the 4c job.
        let (tx0, rx0) = mpsc::sync_channel(1);
        let r0 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(0) }, "zero_override"),
            tx0,
        );
        deliver(r0.effects);
        assert!(matches!(
            rx0.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 0,
                explicit_cpu_cap: false,
                ..
            })
        ));
        s.finish(r.job_id, Some(0), None);
        s.finish(r0.job_id, Some(0), None);

        // Raising max_cpus restores the configured default_cpus=8 instead of staying clamped at 4.
        s.set_budget(Some(16), None, false).unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        let r = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: None }, "restored_default"),
            tx,
        );
        deliver(r.effects);
        assert!(matches!(
            rx.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 8,
                explicit_cpu_cap: true,
                ..
            })
        ));
        assert_eq!(Mode::Shared { cpus: None }.display_short(8), "8");
    }

    #[test]
    fn unsized_job_uses_whole_cpu_pool_without_releasing_sized_slices() {
        let mut s = Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus: 8,
            env_max_cpus: None,
            default_cpus: None,
            max_mem_mb: Some(262144),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::new((0..8).collect()),
            shared_qos: ResolvedQos::Nice,
            hardware: linux_256_hw(),
            hostname: "bigbox".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        });

        let (tx1, rx1) = mpsc::sync_channel(1);
        let (tx2, rx2) = mpsc::sync_channel(1);
        let (tx3, rx3) = mpsc::sync_channel(1);

        let r1 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(2) }, "sized1"),
            tx1,
        );
        deliver(r1.effects);
        let slice1 = match rx1.try_recv().unwrap() {
            GrantEvent::Granted {
                effective_cpus: 2,
                assigned_cpus,
                ..
            } => assigned_cpus,
            other => panic!("unexpected grant for sized1: {other:?}"),
        };
        assert_eq!(slice1, vec![0, 1]);

        let r2 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(0) }, "unrationed"),
            tx2,
        );
        deliver(r2.effects);
        assert!(matches!(
            rx2.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 0,
                assigned_cpus,
                ..
            }) if assigned_cpus == (0..8).collect::<Vec<_>>()
        ));
        assert_eq!(s.snapshot(1).used_cpus, 2);

        // Finishing the unrationed `-c 0` job must not release sized1's slice.
        s.finish(r2.job_id, Some(0), None);

        let r3 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(2) }, "sized2"),
            tx3,
        );
        deliver(r3.effects);
        let slice3 = match rx3.try_recv().unwrap() {
            GrantEvent::Granted {
                effective_cpus: 2,
                assigned_cpus,
                ..
            } => assigned_cpus,
            other => panic!("unexpected grant for sized2: {other:?}"),
        };
        assert_eq!(slice3, vec![2, 3]);
    }

    #[test]
    fn shared_and_exclusive_jobs_respect_l3_and_smt_topology() {
        // 2 LLCs x 4 physical cores x 2 interleaved SMT threads:
        // LLC 0: (0,1), (2,3), (4,5), (6,7); LLC 8: (8,9), (10,11), (12,13), (14,15).
        let cpus: Vec<u32> = (0..16).collect();
        let topo: Vec<cpuset::CpuTopo> = cpus
            .iter()
            .map(|&c| cpuset::CpuTopo {
                cpu: c,
                llc: (c / 8) * 8,
                core: c & !1,
            })
            .collect();
        let mut s = Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus: 16,
            env_max_cpus: None,
            default_cpus: None,
            max_mem_mb: Some(262144),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::with_topology(cpus, &topo),
            shared_qos: ResolvedQos::Nice,
            hardware: linux_256_hw(),
            hostname: "bigbox".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        });

        // Exclusive `-c 4` gets 4 distinct physical cores in one LLC, not 2 cores + 2 SMT siblings.
        let (tx_ex, rx_ex) = mpsc::sync_channel(1);
        let r_ex = enq(
            &mut s,
            make_spec(Mode::Exclusive { cpus: Some(4) }, "ex"),
            tx_ex,
        );
        deliver(r_ex.effects);
        assert!(matches!(
            rx_ex.try_recv(),
            Ok(GrantEvent::Granted { assigned_cpus, .. }) if assigned_cpus == vec![0, 2, 4, 6]
        ));
        s.finish(r_ex.job_id, Some(0), None);

        // Shared `-c 1` jobs spread across both LLCs and remain unaffected by exclusive finish.
        let (tx1, rx1) = mpsc::sync_channel(1);
        let (tx2, rx2) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "s1"), tx1);
        deliver(r1.effects);
        let r2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "s2"), tx2);
        deliver(r2.effects);
        assert!(matches!(
            rx1.try_recv(),
            Ok(GrantEvent::Granted { assigned_cpus, .. }) if assigned_cpus == vec![0]
        ));
        assert!(matches!(
            rx2.try_recv(),
            Ok(GrantEvent::Granted { assigned_cpus, .. }) if assigned_cpus == vec![8]
        ));
    }

    #[test]
    fn dependencies_cascade_on_failure_and_skip_blocking_unrelated() {
        let mut s = mac_scheduler(8);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, rx2) = mpsc::sync_channel(1);
        let (tx3, rx3) = mpsc::sync_channel(1);
        let (tx_indep, rx_indep) = mpsc::sync_channel(1);

        let r1 = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(4) }, "build"),
            tx1,
        );
        deliver(r1.effects);

        let mut sp2 = make_spec(Mode::Exclusive { cpus: None }, "bench");
        sp2.after = vec![r1.job_id];
        let r2 = enq(&mut s, sp2, tx2);
        assert!(!r2.granted_now);

        let mut sp3 = make_spec(Mode::Shared { cpus: Some(4) }, "report");
        sp3.after = vec![r2.job_id];
        let _r3 = enq(&mut s, sp3, tx3);

        let r_indep = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(4) }, "lint"),
            tx_indep,
        );
        deliver(r_indep.effects);
        assert!(r_indep.granted_now);
        assert!(rx_indep.try_recv().is_ok());

        let (_, _, eff) = s.finish(r1.job_id, Some(1), None);
        deliver(eff);
        assert!(matches!(rx2.try_recv(), Ok(GrantEvent::Cancelled { .. })));
        assert!(matches!(rx3.try_recv(), Ok(GrantEvent::Cancelled { .. })));
        s.finish(r_indep.job_id, Some(0), None);
    }

    #[test]
    fn recent_caps_each_origin_separately_and_stays_newest_first() {
        let mut s = mac_scheduler(8);

        let mut managed = make_spec(Mode::Shared { cpus: Some(1) }, "managed-first");
        managed.origin = JobOrigin::Managed;
        let m1 = s.enqueue(managed, None).unwrap();
        s.finish(m1.job_id, Some(0), None);

        for i in 0..(MAX_HISTORY + 5) {
            let (tx, _rx) = mpsc::sync_channel(1);
            let r = enq(
                &mut s,
                make_spec(Mode::Shared { cpus: Some(1) }, &format!("fg-{i}")),
                tx,
            );
            let (_, _, eff) = s.finish(r.job_id, Some(0), None);
            assert!(eff.evicted_log_ids.is_empty());
        }

        // The managed job survived 69 foreground jobs; recent is newest-first.
        assert!(s.find_job(m1.job_id).is_some());
        let snap = s.snapshot(1);
        assert_eq!(snap.recent.len(), MAX_HISTORY + 1);
        assert_eq!(snap.recent.last().unwrap().id, m1.job_id);
        assert!(snap.recent.windows(2).all(|w| w[0].id > w[1].id));

        // 64 more managed jobs evict the oldest managed job without touching foreground entries.
        let mut evicted = Vec::new();
        for i in 0..MAX_HISTORY {
            let mut sp = make_spec(Mode::Shared { cpus: Some(1) }, &format!("m-{i}"));
            sp.origin = JobOrigin::Managed;
            let r = s.enqueue(sp, None).unwrap();
            let (_, _, eff) = s.finish(r.job_id, Some(0), None);
            evicted.extend(eff.evicted_log_ids);
        }
        assert_eq!(evicted, vec![m1.job_id]);
        assert!(s.find_job(m1.job_id).is_none());
        assert_eq!(
            s.snapshot(1)
                .recent
                .iter()
                .filter(|j| j.origin == JobOrigin::Lease)
                .count(),
            MAX_HISTORY
        );
    }

    #[test]
    fn wait_deadlock_detects_all_blocked_cases_and_allows_non_deadlock() {
        // 1. Waiter is exclusive.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Exclusive { cpus: None }, "ex"), tx1);
        let r2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "ch"), tx2);
        assert!(s.wait_deadlock(r2.job_id, r1.job_id).is_some());

        // 2. Target is exclusive.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "sh"), tx1);
        let r2 = enq(&mut s, make_spec(Mode::Exclusive { cpus: None }, "ex"), tx2);
        assert!(s.wait_deadlock(r2.job_id, r1.job_id).is_some());

        // 3. Shared locks intersect.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let mut sp1 = make_spec(Mode::Shared { cpus: Some(1) }, "l1");
        sp1.locks = vec!["gpu0".into()];
        let mut sp2 = make_spec(Mode::Shared { cpus: Some(1) }, "l2");
        sp2.locks = vec!["gpu0".into()];
        let r1 = enq(&mut s, sp1, tx1);
        let r2 = enq(&mut s, sp2, tx2);
        assert!(s.wait_deadlock(r2.job_id, r1.job_id).is_some());

        // 4. Target depends on waiter (after and after_any).
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "p"), tx1);
        let mut sp2 = make_spec(Mode::Shared { cpus: Some(1) }, "a");
        sp2.after = vec![r1.job_id];
        let mut sp3 = make_spec(Mode::Shared { cpus: Some(1) }, "aa");
        sp3.after_any = vec![r1.job_id];
        let r2 = enq(&mut s, sp2, tx2);
        let r3 = enq(&mut s, sp3, tx3);
        assert!(s.wait_deadlock(r2.job_id, r1.job_id).is_some());
        assert!(s.wait_deadlock(r3.job_id, r1.job_id).is_some());

        // 5. CPU sum exceeds max_cpus.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(3) }, "c1"), tx1);
        let r2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(2) }, "c2"), tx2);
        assert!(s.wait_deadlock(r2.job_id, r1.job_id).is_some());

        // 6. Mem sum exceeds max_mem (32768).
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let mut sp1 = make_spec(Mode::Shared { cpus: Some(1) }, "m1");
        sp1.mem_mb = 20000;
        let mut sp2 = make_spec(Mode::Shared { cpus: Some(1) }, "m2");
        sp2.mem_mb = 16000;
        let r1 = enq(&mut s, sp1, tx1);
        let r2 = enq(&mut s, sp2, tx2);
        assert!(s.wait_deadlock(r2.job_id, r1.job_id).is_some());

        // 7. Non-deadlock: queued only behind an unrelated third job; fits alongside waiter.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(2) }, "w"), tx1);
        let _other = enq(&mut s, make_spec(Mode::Shared { cpus: Some(2) }, "o"), tx2);
        let r3 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(2) }, "t"), tx3);
        assert!(!r3.granted_now);
        assert!(s.wait_deadlock(r3.job_id, r1.job_id).is_none());

        // 8. Explicitly unrationed (`-c 0`) queued job (e.g. waiting on unrelated lock) is not CPU-deadlocked even after max_cpus drops.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(4) }, "w"), tx1);
        let mut sp2 = make_spec(Mode::Shared { cpus: Some(0) }, "locker");
        sp2.locks = vec!["db".into()];
        let _r2 = enq(&mut s, sp2, tx2);
        s.set_budget(Some(2), None, false).unwrap();
        let mut sp3 = make_spec(Mode::Shared { cpus: Some(0) }, "u");
        sp3.locks = vec!["db".into()];
        let r3 = enq(&mut s, sp3, tx3);
        assert!(!r3.granted_now);
        assert!(s.wait_deadlock(r3.job_id, r1.job_id).is_none());

        // 9. Exclusive barrier ahead of target blocks target behind waiter.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "w"), tx1);
        let _ex = enq(&mut s, make_spec(Mode::Exclusive { cpus: None }, "ex"), tx2);
        let r3 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "t"), tx3);
        assert!(!r3.granted_now);
        assert!(s.wait_deadlock(r3.job_id, r1.job_id).is_some());

        // 10. CPU barrier: max_cpus=4, waiter(2c) running, mid(3c) queued, target(1c) queued.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(2) }, "w"), tx1);
        let _mid = enq(&mut s, make_spec(Mode::Shared { cpus: Some(3) }, "m"), tx2);
        let r3 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "t"), tx3);
        assert!(!r3.granted_now);
        assert!(s.wait_deadlock(r3.job_id, r1.job_id).is_some());

        // 11. Transitive --after chain back to waiter.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "w"), tx1);
        let mut sp2 = make_spec(Mode::Shared { cpus: Some(1) }, "m");
        sp2.after = vec![r1.job_id];
        let r2 = enq(&mut s, sp2, tx2);
        let mut sp3 = make_spec(Mode::Shared { cpus: Some(1) }, "t");
        sp3.after = vec![r2.job_id];
        let r3 = enq(&mut s, sp3, tx3);
        assert!(s.wait_deadlock(r3.job_id, r1.job_id).is_some());

        // 12. Paused scheduler alone is not a deadlock if target would fit once unpaused.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let r1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "w"), tx1);
        s.pause();
        let r2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "t"), tx2);
        assert!(!r2.granted_now);
        assert!(s.wait_deadlock(r2.job_id, r1.job_id).is_none());

        // 13. Two parents each waiting on a queued child deadlock once the first wait is active.
        let mut s = mac_scheduler(2);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let (tx4, _rx4) = mpsc::sync_channel(1);
        let p1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "p1"), tx1);
        let p2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "p2"), tx2);
        let c1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "c1"), tx3);
        let c2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "c2"), tx4);
        assert!(p1.granted_now && p2.granted_now && !c1.granted_now && !c2.granted_now);
        assert!(s.wait_deadlock(c1.job_id, p1.job_id).is_none());
        s.register_wait(p1.job_id, c1.job_id);
        assert!(s.wait_deadlock(c2.job_id, p2.job_id).is_some());
        s.unregister_wait(p1.job_id, c1.job_id);
        assert!(s.wait_deadlock(c2.job_id, p2.job_id).is_none());

        // 14. Fixed-point release: p1 waits on running c1, which finishes and frees p1 so c2 fits.
        let mut s = mac_scheduler(3);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let (tx4, _rx4) = mpsc::sync_channel(1);
        let p1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "p1"), tx1);
        let p2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "p2"), tx2);
        let c1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "c1"), tx3);
        let c2 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(2) }, "c2"), tx4);
        assert!(p1.granted_now && p2.granted_now && c1.granted_now && !c2.granted_now);
        s.register_wait(p1.job_id, c1.job_id);
        assert!(s.wait_deadlock(c2.job_id, p2.job_id).is_none());

        // 15. Nested wait chain: p1 waits on running c1 while c1 tries to wait on queued g1.
        let mut s = mac_scheduler(2);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let (tx3, _rx3) = mpsc::sync_channel(1);
        let p1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "p1"), tx1);
        let c1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "c1"), tx2);
        let g1 = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "g1"), tx3);
        assert!(p1.granted_now && c1.granted_now && !g1.granted_now);
        s.register_wait(p1.job_id, c1.job_id);
        assert!(s.wait_deadlock(g1.job_id, c1.job_id).is_some());

        // 16. Self-wait and running-job wait cycles are detected immediately.
        let mut s = mac_scheduler(4);
        let (tx1, _rx1) = mpsc::sync_channel(1);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let a = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "a"), tx1);
        let b = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "b"), tx2);
        assert!(a.granted_now && b.granted_now);
        assert!(s.wait_deadlock(a.job_id, a.job_id).is_some());
        assert!(s.wait_deadlock(b.job_id, a.job_id).is_none());
        s.register_wait(a.job_id, b.job_id);
        assert!(s.wait_deadlock(a.job_id, b.job_id).is_some());
    }

    #[test]
    fn pinned_job_survives_history_eviction_until_unpinned() {
        let mut s = mac_scheduler(8);
        let mut parent = make_spec(Mode::Shared { cpus: Some(1) }, "parent");
        parent.origin = JobOrigin::Managed;
        let p = s.enqueue(parent, None).unwrap();
        s.pin_job(p.job_id);

        for i in 0..MAX_HISTORY {
            let mut dep = make_spec(Mode::Shared { cpus: Some(1) }, &format!("dep-{i}"));
            dep.origin = JobOrigin::Managed;
            dep.after = vec![p.job_id];
            s.enqueue(dep, None).unwrap();
        }

        // Failing parent cancels all 64 dependents in the same finish() call, yet parent remains
        // visible because it is pinned (oldest unpinned dependent is evicted instead).
        let (_, _, eff) = s.finish(p.job_id, Some(1), None);
        assert!(s.find_job(p.job_id).is_some());
        assert!(!eff.evicted_log_ids.contains(&p.job_id));

        // Unpinning allows normal eviction once another managed job pushes history past MAX_HISTORY.
        let _ = s.unpin_job(p.job_id);
        let mut extra = make_spec(Mode::Shared { cpus: Some(1) }, "extra");
        extra.origin = JobOrigin::Managed;
        let e = s.enqueue(extra, None).unwrap();
        let (_, _, eff2) = s.finish(e.job_id, Some(0), None);
        assert_eq!(eff2.evicted_log_ids, vec![p.job_id]);
        assert!(s.find_job(p.job_id).is_none());
    }

    #[test]
    fn exclusive_respects_budget_and_reset_restores_defaults() {
        let mut s = mac_scheduler(12); // max_cpus = 12, max_mem = 32G, host = 18c / 64G
        let mut big_shared = make_spec(Mode::Shared { cpus: Some(1) }, "shared-big");
        big_shared.mem_mb = 40_000;
        assert!(s.enqueue(big_shared, None).is_err());

        // Exclusive memory is bounded by max_mem just like shared jobs.
        let mut big_ex = make_spec(Mode::Exclusive { cpus: None }, "ex-big");
        big_ex.mem_mb = 40_000;
        assert!(s.enqueue(big_ex, None).is_err());

        // Exclusive CPUs take the active max_cpus budget (12, not 18).
        let (tx1, rx1) = mpsc::sync_channel(1);
        let mut ex_fit = make_spec(Mode::Exclusive { cpus: None }, "ex-fit");
        ex_fit.mem_mb = 24_576;
        let r = enq(&mut s, ex_fit, tx1);
        assert!(r.granted_now);
        deliver(r.effects);
        assert!(matches!(
            rx1.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 12,
                ..
            })
        ));
        s.finish(r.job_id, Some(0), None);

        // Lowering max_cpus caps subsequent exclusive jobs too, and lowering max_mem
        // below a queued exclusive job's memory requirement is rejected.
        let (tx_hold, _rx_hold) = mpsc::sync_channel(1);
        let hold = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(2) }, "hold"),
            tx_hold,
        );
        assert!(hold.granted_now);

        let (tx_qex, rx_qex) = mpsc::sync_channel(1);
        let mut qex = make_spec(Mode::Exclusive { cpus: None }, "qex");
        qex.mem_mb = 16_384;
        let q = enq(&mut s, qex, tx_qex);
        assert!(!q.granted_now);
        assert!(s.set_budget(None, Some(8192), false).is_err());

        s.set_budget(Some(4), None, false).unwrap();
        let (_, _, eff) = s.finish(hold.job_id, Some(0), None);
        deliver(eff);
        assert!(matches!(
            rx_qex.try_recv(),
            Ok(GrantEvent::Granted {
                effective_cpus: 4,
                ..
            })
        ));
        s.finish(q.job_id, Some(0), None);

        s.set_budget(Some(4), Some(8192), false).unwrap();
        // Sticky budgets are persisted to config.json, so they do not block idle shutdown.
        assert!(s.is_idle_for_shutdown(0, 0, true));
        s.set_budget(None, None, true).unwrap();
        // Reset restores hardware defaults (18 CPUs, 64G RAM) when no env overrides are set.
        assert_eq!(s.snapshot(1).max_cpus, 18);
        assert_eq!(s.snapshot(1).max_mem_mb, Some(65536));
        assert!(s.is_idle_for_shutdown(0, 0, true));
    }

    #[test]
    fn duplicate_pid_registration_and_idempotent_cancel() {
        let mut s = mac_scheduler(4);

        let mut m = make_spec(Mode::Shared { cpus: Some(2) }, "managed");
        m.origin = JobOrigin::Managed;
        let mr = s.enqueue(m, None).unwrap();
        let eff_reg = s.register_child_pgid(mr.job_id, 500, Some(1000), None);
        assert!(eff_reg.kill_targets.is_empty());
        // Duplicate registration must be ignored.
        let _ = s.register_child_pgid(mr.job_id, 999, Some(2000), None);
        assert_eq!(s.find_job(mr.job_id).unwrap().pid, Some(500));

        // First cancel emits one pinned KillTarget; second cancel is idempotent.
        let c1 = s.cancel(mr.job_id, "cancelled by user");
        assert!(c1.found);
        assert_eq!(c1.effects.kill_targets.len(), 1);
        assert!(c1.effects.kill_targets[0].target.pinned);
        assert!(s.is_teardown_in_progress(mr.job_id));
        assert!(s.has_active_teardowns());
        let c2 = s.cancel(mr.job_id, "second cancel");
        assert!(c2.found);
        assert!(c2.effects.kill_targets.is_empty());

        s.report_managed_root_exited(mr.job_id);
        s.report_teardown_done(mr.job_id);
        assert!(!s.is_teardown_in_progress(mr.job_id));
        assert!(!s.has_active_teardowns());
        let _ = s.finish(mr.job_id, Some(143), None);

        // Verified foreground lease cancel is daemon-owned (no duplicate live cancel_lease_ids);
        // disconnect while teardown is already in progress must not spawn a second teardown.
        let (tx, _rx) = mpsc::sync_channel(1);
        let lr = enq(&mut s, make_spec(Mode::Shared { cpus: Some(1) }, "fg"), tx);
        let _ = s.register_child_pgid(lr.job_id, 600, Some(3000), Some(50));
        let lc1 = s.cancel(lr.job_id, "cancelled by user");
        assert!(lc1.effects.cancel_lease_ids.is_empty());
        assert_eq!(lc1.effects.kill_targets.len(), 1);
        assert!(!lc1.effects.kill_targets[0].target.pinned);
        assert_eq!(lc1.effects.kill_targets[0].target.root_sid, Some(50));
        assert!(s.has_active_teardowns());
        let lc2 = s.cancel(lr.job_id, "second cancel");
        assert!(lc2.effects.cancel_lease_ids.is_empty());
        assert!(lc2.effects.kill_targets.is_empty());
        assert!(
            s.begin_disconnect_teardown(lr.job_id, "client disconnected")
                .is_none()
        );
        s.report_teardown_done(lr.job_id);
        assert!(!s.has_active_teardowns());
        let _ = s.finish(lr.job_id, Some(143), None);

        // Unregistered foreground lease (e.g. cross-PID-ns) notifies the client once; a late
        // RegisterPid plus second cancel must not start a duplicate daemon teardown, while
        // client disconnect can still reclaim ownership.
        let (tx_ns, _rx_ns) = mpsc::sync_channel(1);
        let lr_ns = enq(
            &mut s,
            make_spec(Mode::Shared { cpus: Some(1) }, "fg-ns"),
            tx_ns,
        );
        let lc_ns = s.cancel(lr_ns.job_id, "cancelled by user");
        assert_eq!(lc_ns.effects.cancel_lease_ids.len(), 1);
        assert!(lc_ns.effects.kill_targets.is_empty());
        let late_reg = s.register_child_pgid(lr_ns.job_id, 650, Some(3500), Some(50));
        assert!(late_reg.kill_targets.is_empty());
        let lc_ns2 = s.cancel(lr_ns.job_id, "second cancel");
        assert!(lc_ns2.effects.cancel_lease_ids.is_empty());
        assert!(lc_ns2.effects.kill_targets.is_empty());
        assert!(
            s.begin_disconnect_teardown(lr_ns.job_id, "client disconnected")
                .is_some()
        );
        s.report_teardown_done(lr_ns.job_id);
        let _ = s.finish(lr_ns.job_id, Some(143), None);

        // Normal managed exit before cancel rejects late cancel and is not counted as cancelled on shutdown.
        let mut m2 = make_spec(Mode::Shared { cpus: Some(1) }, "managed2");
        m2.origin = JobOrigin::Managed;
        let mr2 = s.enqueue(m2, None).unwrap();
        let _ = s.register_child_pgid(mr2.job_id, 700, Some(4000), None);
        s.report_managed_root_exited(mr2.job_id);
        let late = s.cancel(mr2.job_id, "too late");
        assert!(!late.found);
        assert!(late.effects.kill_targets.is_empty());
        assert_eq!(s.begin_shutdown().cancelled_submitted, 0);
        assert!(!s.has_active_teardowns());
    }

    #[test]
    fn cpu_job_behind_memory_barrier_reports_memory_blocker() {
        let mut s = Scheduler::new(SchedulerConfig {
            initial_next_id: 1,
            max_cpus: 4,
            env_max_cpus: None,
            default_cpus: None,
            max_mem_mb: Some(32 * 1024),
            env_max_mem_mb: None,
            cpu_pool: CpuPool::new(Vec::new()),
            shared_qos: ResolvedQos::None,
            hardware: linux_256_hw(),
            hostname: "linux".into(),
            idle_secs: 600,
            allow_submit: true,
            disable_auto_exit: false,
        });

        // Zero-memory CPU job queued behind a memory-blocked CPU barrier while only `-c 0 --mem`
        // is running reports the memory blocker instead of `None`.
        let (tx1, _) = mpsc::sync_channel(1);
        let mut j1 = make_spec(Mode::Shared { cpus: Some(0) }, "mem-holder");
        j1.mem_mb = 24 * 1024;
        let r1 = enq(&mut s, j1, tx1);
        assert!(r1.granted_now);

        let (tx2, _) = mpsc::sync_channel(1);
        let mut j2 = make_spec(Mode::Shared { cpus: Some(2) }, "mem-waiter");
        j2.mem_mb = 16 * 1024;
        let r2 = enq(&mut s, j2, tx2);
        assert!(!r2.granted_now);

        let (tx3, _) = mpsc::sync_channel(1);
        let j3 = make_spec(Mode::Shared { cpus: Some(2) }, "cpu-behind-mem");
        let r3 = enq(&mut s, j3, tx3);
        assert!(!r3.granted_now);
        assert_eq!(r3.waiting_on.as_deref(), Some("memory 24G/32G in use"));
        let snap = s.snapshot(1);
        assert_eq!(
            snap.queued[1].waiting_on.as_deref(),
            Some("memory 24G/32G in use")
        );
    }
}
