use crate::config::{self, ResolvedQos};
use crate::cpuset;
use crate::protocol::{JobId, Mode};
use crate::sys::{self, ForegroundSignalGuard, JobTarget, TtyForegroundGuard};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;

pub const THREAD_ENV_VARS: &[&str] = &[
    "CARGO_BUILD_JOBS",
    "RUST_TEST_THREADS",
    "NEXTEST_TEST_THREADS",
    "GOMAXPROCS",
    "CMAKE_BUILD_PARALLEL_LEVEL",
    "RAYON_NUM_THREADS",
    "OMP_NUM_THREADS",
    "OPENBLAS_NUM_THREADS",
    "MKL_NUM_THREADS",
    "VECLIB_MAXIMUM_THREADS",
    "NUMEXPR_NUM_THREADS",
    "POLARS_MAX_THREADS",
    "TOKIO_WORKER_THREADS",
];

pub struct SpawnSpec<'a> {
    pub job_id: Option<JobId>,
    pub daemon_socket: Option<&'a Path>,
    pub mode: Mode,
    pub effective_cpus: u32,
    pub explicit_cpu_cap: bool,
    pub host_total_cpus: u32,
    pub assigned_cpus: &'a [u32],
    /// Hard Linux cgroup v2 `CPUQuota` (`<n * 100>%`) cap, enforced via
    /// `systemd-run --user --scope` if enabled and available.
    pub cpu_quota_cpus: Option<u32>,
    /// Config-file default for Linux cgroup v2 CPU limits when `RATION_CPU_QUOTA` is unset.
    pub cpu_quota_default: bool,
    pub mem_mb: u64,
    pub qos: ResolvedQos,
    pub env_caps: bool,
    pub cwd: Option<&'a Path>,
    pub argv: &'a [String],
    pub shell: Option<&'a str>,
    pub env: Option<&'a BTreeMap<String, String>>,
    pub set_env: &'a BTreeMap<String, String>,
}

/// Return the Linux `CPUQuota` cap (`Some(effective_cpus)`) when the job's CPU budget is positive
/// and below its execution ceiling (from `assigned_cpus` or `caller_ceiling`, capped at
/// `host_total_cpus`).
pub fn compute_cpu_quota_cpus(
    effective_cpus: u32,
    host_total_cpus: u32,
    assigned_cpus: &[u32],
    caller_ceiling: &[u32],
) -> Option<u32> {
    let host_cap = host_total_cpus.max(1);
    let ceiling = if !assigned_cpus.is_empty() {
        (assigned_cpus.len() as u32).min(host_cap)
    } else if !caller_ceiling.is_empty() {
        (caller_ceiling.len() as u32).min(host_cap)
    } else {
        host_cap
    };
    (effective_cpus > 0 && effective_cpus < ceiling).then_some(effective_cpus)
}

pub fn collect_process_env() -> BTreeMap<String, String> {
    // Drop inherited thread caps when submitting from inside another job so the new job's
    // CPU budget applies instead of clamping to the parent's cap. Also strip
    // `RATION_JOB_SOCKET` and absolutize relative coordination paths against the submitter's cwd.
    let strip_thread_caps = config::env_is_truthy("RATION_HELD");
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| {
            k.as_str() != "RATION_JOB_SOCKET"
                && (!strip_thread_caps || !THREAD_ENV_VARS.contains(&k.as_str()))
        })
        .map(|(k, v)| {
            if COORDINATION_PATH_ENV_VARS.contains(&k.as_str())
                && !v.trim().is_empty()
                && Path::new(v.trim()).is_relative()
            {
                let abs = config::absolutize_path(PathBuf::from(v.trim()));
                if let Some(s) = abs.to_str() {
                    return (k, s.to_string());
                }
            }
            (k, v)
        })
        .collect()
}

fn expand_tilde(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if s == "~" {
        return config::home_dir();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return config::home_dir().join(rest);
    }
    path.to_path_buf()
}

pub fn resolve_submit_cwd(raw: Option<&str>) -> Result<String, String> {
    let cwd_err = |e| format!("could not determine current working directory: {e} (pass --cwd)");
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => {
            let expanded = expand_tilde(Path::new(c));
            let abs = if expanded.is_relative() {
                let base = std::env::current_dir().map_err(cwd_err)?;
                config::absolutize_path(base.join(expanded))
            } else {
                config::absolutize_path(expanded)
            };
            Ok(abs.display().to_string())
        }
        None => std::env::current_dir()
            .map(|p| p.display().to_string())
            .map_err(cwd_err),
    }
}

fn effective_path_env(
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
) -> Option<OsString> {
    set_env
        .get("PATH")
        .map(OsString::from)
        .or_else(|| match env {
            Some(e) => e.get("PATH").map(OsString::from),
            None => std::env::var_os("PATH"),
        })
}

fn resolve_bash(
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
) -> String {
    if let Some(paths) = effective_path_env(env, set_env) {
        for dir in std::env::split_paths(&paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let cand = dir.join("bash");
            if sys::is_executable(&cand) {
                return cand.display().to_string();
            }
        }
    }
    if Path::new("/bin/bash").exists() {
        "/bin/bash".to_string()
    } else {
        "/bin/sh".to_string()
    }
}

fn resolve_program_and_args(
    argv: &[String],
    shell: Option<&str>,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
) -> io::Result<(String, Vec<String>)> {
    if let Some(script) = shell {
        let shell_bin = resolve_bash(env, set_env);
        Ok((shell_bin, vec!["-c".to_string(), script.to_string()]))
    } else if let Some((first, rest)) = argv.split_first() {
        Ok((first.clone(), rest.to_vec()))
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidInput, "empty command"))
    }
}

fn has_shell_operators(prog: &str) -> bool {
    prog.contains(|c: char| "&|;<>$".contains(c))
}

pub fn shell_snippet_hint(prog: &str) -> Option<&'static str> {
    if has_shell_operators(prog) {
        Some("to run a shell command string or pipeline, use --shell '<script>'")
    } else if prog.chars().any(char::is_whitespace) {
        Some("to run a command string, use --shell '<script>' or split arguments after --")
    } else {
        None
    }
}

pub fn format_command_not_found(prog: &str) -> String {
    match shell_snippet_hint(prog) {
        Some(hint) => format!("command not found: '{prog}' ({hint})"),
        None => format!("command not found: {prog}"),
    }
}

pub fn format_spawn_error(prog: Option<&str>, is_shell: bool, err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::NotFound
        && err.get_ref().is_none()
        && !is_shell
        && let Some(p) = prog
        && let Some(hint) = shell_snippet_hint(p)
    {
        return format!("failed to execute '{p}': {err} ({hint})");
    }
    match prog {
        Some(p) if !is_shell && err.get_ref().is_none() => {
            format!("failed to execute '{p}': {err}")
        }
        _ => format!("failed to execute command: {err}"),
    }
}

pub fn validate_cwd(dir: &Path) -> io::Result<PathBuf> {
    let resolved = expand_tilde(dir);
    let shown = || {
        config::absolutize_path(resolved.clone())
            .display()
            .to_string()
    };
    match std::fs::metadata(&resolved) {
        Ok(meta) if !meta.is_dir() => Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!(
                "working directory '{}' is not a directory (check --cwd)",
                shown()
            ),
        )),
        Ok(_) => {
            use std::os::unix::ffi::OsStrExt;
            let c_path = std::ffi::CString::new(resolved.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "working directory contains NUL byte (check --cwd)",
                )
            })?;
            if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } != 0 {
                let err = io::Error::last_os_error();
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "cannot access working directory '{}': {err} (check --cwd)",
                        shown()
                    ),
                ));
            }
            Ok(resolved)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "working directory '{}' does not exist (check --cwd)",
                shown()
            ),
        )),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!(
                "cannot access working directory '{}': {e} (check --cwd)",
                shown()
            ),
        )),
    }
}

pub fn command_exists(prog: &str, cwd: Option<&Path>, set_env: &BTreeMap<String, String>) -> bool {
    resolve_executable_path(prog, cwd, None, set_env).is_some()
}

fn resolve_executable_path(
    prog: &str,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    if prog.is_empty() {
        return None;
    }
    let base_dir = cwd.filter(|d| !d.as_os_str().is_empty()).map(expand_tilde);
    let resolve_rel = |p: &Path| -> PathBuf {
        match &base_dir {
            Some(dir) => dir.join(p),
            None => p.to_path_buf(),
        }
    };

    if prog.contains('/') {
        let p = Path::new(prog);
        let cand = if p.is_absolute() {
            p.to_path_buf()
        } else {
            resolve_rel(p)
        };
        return sys::is_executable(&cand).then_some(cand);
    }

    let path_val = match effective_path_env(env, set_env) {
        Some(v) if v.is_empty() => return None,
        Some(v) => v,
        None => OsString::from("/usr/bin:/bin"),
    };

    for dir in std::env::split_paths(&path_val) {
        let cand = if dir.as_os_str().is_empty() {
            resolve_rel(Path::new(prog))
        } else if dir.is_relative() {
            resolve_rel(&dir).join(prog)
        } else {
            dir.join(prog)
        };
        if sys::is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

const COORDINATION_PATH_ENV_VARS: &[&str] = &[
    "RATION_STATE_DIR",
    "RATION_SOCKET",
    "RATION_CONFIG",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
];

fn apply_cwd_and_coordination_paths(
    cmd: &mut Command,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
) -> io::Result<()> {
    let Some(dir) = cwd.filter(|d| !d.as_os_str().is_empty()) else {
        return Ok(());
    };
    cmd.current_dir(validate_cwd(dir)?);
    // Propagate absolutized relative coordination paths when `--cwd` changes directories so
    // nested `ration` or `cargo` shim calls still find the same daemon.
    for &var in COORDINATION_PATH_ENV_VARS {
        if set_env.contains_key(var) {
            continue;
        }
        let val = match env {
            Some(env) => env.get(var).cloned(),
            None => config::env_non_empty(var),
        };
        if let Some(v) = val
            && !v.trim().is_empty()
            && Path::new(v.trim()).is_relative()
        {
            cmd.env(var, config::absolutize_path(PathBuf::from(v.trim())));
        }
    }
    Ok(())
}

pub struct PreparedCommand {
    cmd: Command,
    systemd_scope_unit: Option<String>,
    warning: Option<String>,
}

impl PreparedCommand {
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }
}

pub struct SpawnedManaged {
    pub child: Child,
    pub systemd_scope_unit: Option<String>,
}

fn build_command(spec: &SpawnSpec<'_>, new_session: bool) -> io::Result<PreparedCommand> {
    let (inner_prog, inner_args) =
        resolve_program_and_args(spec.argv, spec.shell, spec.env, spec.set_env)?;
    let mut quota_wrap = None;
    let mut warning = None;
    if let Some(quota_cpus) = spec.cpu_quota_cpus
        && let Some(resolved_prog) =
            resolve_executable_path(&inner_prog, spec.cwd, spec.env, spec.set_env)
    {
        // Resolve to an absolute path before checking for `$` (without `canonicalize()`, to keep
        // symlink argv[0] intact) so `--expand-environment=no` also covers `$` from `--cwd` or
        // `PATH`.
        let abs_prog = config::absolutize_path(resolved_prog);
        let prog_arg = abs_prog
            .to_str()
            .map(str::to_string)
            .unwrap_or_else(|| inner_prog.clone());
        let cpu_quota_enabled =
            config::resolve_cpu_quota_enabled(spec.env, spec.set_env, spec.cpu_quota_default);
        let low_priority = spec.qos != ResolvedQos::None;
        match sys::systemd_cpu_quota_prefix(
            quota_cpus,
            cpu_quota_enabled,
            low_priority,
            spec.env,
            spec.set_env,
            &inner_prog,
            &prog_arg,
            &inner_args,
        ) {
            sys::SystemdQuotaOutcome::Wrap(wrap) => {
                quota_wrap = Some((wrap, prog_arg));
            }
            sys::SystemdQuotaOutcome::Skip => {}
            sys::SystemdQuotaOutcome::Unavailable(reason) => {
                warning = Some(format!("{quota_cpus}-CPU limit is not enforced ({reason})"));
            }
        }
    }
    let (mut cmd, min_nice, systemd_scope_unit) = if let Some((wrap, prog_arg)) = quota_wrap {
        let (first, rest) = wrap.argv.split_first().unwrap();
        let mut all_args = rest.to_vec();
        all_args.push(prog_arg);
        all_args.extend(inner_args.iter().cloned());
        let (c, nice) = wrap_with_qos(spec.qos, first, &all_args)?;
        (c, nice, Some(wrap.unit_name))
    } else {
        let (c, nice) = wrap_with_qos(spec.qos, &inner_prog, &inner_args)?;
        (c, nice, None)
    };

    // The program is looked up in the job's PATH, since exec searches the child's environment.
    if let Some(env) = spec.env {
        cmd.env_clear();
        cmd.envs(env);
    }

    // Never leak internal control vars or stale parent job vars into child commands.
    cmd.env_remove("RATION_SHIM_PID");
    cmd.env_remove("RATION_SHIM_DEPTH");
    cmd.env_remove("RATION_JOB_SOCKET");
    cmd.env_remove("RATION_CPU_LIST");
    cmd.env_remove("RATION_MEM_MB");
    cmd.env_remove("RATION_BYPASS");
    cmd.env_remove("RATION_REMOTE_HOST");

    // When launching an independent foreground job from inside an outer `ration` job (e.g.
    // targeting a separate daemon or after stale `RATION_HELD`), drop inherited thread caps so
    // the new job's CPU budget applies instead of clamping to the parent job's cap.
    let strip_inherited_thread_caps = spec.env.is_none() && config::env_is_truthy("RATION_HELD");
    if strip_inherited_thread_caps {
        for &var in THREAD_ENV_VARS {
            cmd.env_remove(var);
        }
    }

    apply_cwd_and_coordination_paths(&mut cmd, spec.cwd, spec.env, spec.set_env)?;
    cmd.envs(spec.set_env);

    if let Some(job_id) = spec.job_id {
        cmd.env("RATION_HELD", "1");
        cmd.env("RATION_JOB_ID", job_id.to_string());
        if let Some(sock) = spec.daemon_socket {
            cmd.env("RATION_JOB_SOCKET", sock);
        }
    } else {
        cmd.env_remove("RATION_HELD");
        cmd.env_remove("RATION_JOB_ID");
    }
    cmd.env(
        "RATION_MODE",
        if spec.mode.is_exclusive() {
            "exclusive"
        } else {
            "shared"
        },
    );
    let ration_cpus = if spec.effective_cpus > 0 {
        spec.effective_cpus
    } else if !spec.assigned_cpus.is_empty() {
        (spec.assigned_cpus.len() as u32)
            .min(spec.host_total_cpus.max(1))
            .max(1)
    } else {
        spec.host_total_cpus
    };
    cmd.env("RATION_CPUS", ration_cpus.to_string());
    if !spec.assigned_cpus.is_empty() {
        cmd.env(
            "RATION_CPU_LIST",
            cpuset::format_cpulist(spec.assigned_cpus),
        );
    }
    if spec.mem_mb > 0 {
        cmd.env("RATION_MEM_MB", spec.mem_mb.to_string());
    }

    let assigned_is_subset = !spec.assigned_cpus.is_empty()
        && ((spec.assigned_cpus.len() as u32) < spec.host_total_cpus
            || spec.effective_cpus < spec.assigned_cpus.len() as u32);
    let apply_thread_caps = spec.env_caps
        && spec.effective_cpus > 0
        && (spec.explicit_cpu_cap
            || assigned_is_subset
            || spec.effective_cpus < spec.host_total_cpus);

    if apply_thread_caps {
        let cap = spec.effective_cpus;
        for &var in THREAD_ENV_VARS {
            // Respect explicit `--env` overrides rather than silently clobbering them.
            if spec.set_env.contains_key(var) {
                continue;
            }
            let existing = match spec.env {
                Some(env) => env.get(var).cloned(),
                None if strip_inherited_thread_caps => None,
                None => std::env::var(var).ok(),
            };
            let target = existing
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&v| v > 0 && v < cap)
                .unwrap_or(cap);
            cmd.env(var, target.to_string());
        }
    }

    sys::configure_child_process(&mut cmd, new_session, spec.assigned_cpus, min_nice);
    Ok(PreparedCommand {
        cmd,
        systemd_scope_unit,
        warning,
    })
}

fn wrap_with_qos(
    qos: ResolvedQos,
    prog: &str,
    args: &[String],
) -> io::Result<(Command, Option<i32>)> {
    #[cfg(target_os = "macos")]
    if matches!(qos, ResolvedQos::Background | ResolvedQos::Utility) {
        use std::os::unix::process::CommandExt;
        let exe = std::env::current_exe().map(|p| sys::resolve_live_exe(&p))?;
        let mut c = Command::new(exe);
        // Set arg0 so re-exec through a cargo shim symlink is not misclassified as the shim.
        c.arg0("ration");
        c.args(["_qos", qos.as_str(), "--", prog]);
        c.args(args);
        return Ok((c, None));
    }

    let mut c = Command::new(prog);
    c.args(args);
    let min_nice = match qos {
        ResolvedQos::None => None,
        _ => Some(10),
    };
    Ok((c, min_nice))
}

pub fn prepare_foreground(spec: &SpawnSpec<'_>) -> io::Result<PreparedCommand> {
    build_command(spec, false)
}

pub fn run_prepared_foreground<F, E>(
    prepared: PreparedCommand,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
    on_spawn: F,
    on_child_exited: E,
) -> io::Result<i32>
where
    F: FnOnce(u32, Option<u64>, Option<u32>),
    E: FnOnce(),
{
    run_foreground_cmd(
        prepared.cmd,
        prepared.systemd_scope_unit,
        env,
        set_env,
        on_spawn,
        on_child_exited,
    )
}

/// Run a nested foreground command in the caller's process group without modifying inherited
/// `RATION_*` variables or QoS, so cancelling the enclosing ration job terminates it too.
pub fn run_foreground_nested(
    cwd: Option<&Path>,
    argv: &[String],
    shell: Option<&str>,
    set_env: &BTreeMap<String, String>,
) -> io::Result<i32> {
    let (prog, args) = resolve_program_and_args(argv, shell, None, set_env)?;
    let mut cmd = Command::new(prog);
    cmd.args(args);
    apply_cwd_and_coordination_paths(&mut cmd, cwd, None, set_env)?;
    cmd.envs(set_env);
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let guard = ForegroundSignalGuard::install_for_shared_pgrp();
    let mut child = cmd.spawn()?;
    guard.attach_shared_pgrp_pid(child.id());
    let status = child.wait()?;
    // Clear the reaped child PID immediately so a late signal cannot hit a reused PID.
    drop(guard);
    let code = status_to_code(status);
    if let Some(sig) = ForegroundSignalGuard::received_signal()
        && code == 0
    {
        return Ok(128 + sig);
    }
    Ok(code)
}

fn run_foreground_cmd<F, E>(
    mut cmd: Command,
    systemd_scope_unit: Option<String>,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
    on_spawn: F,
    on_child_exited: E,
) -> io::Result<i32>
where
    F: FnOnce(u32, Option<u64>, Option<u32>),
    E: FnOnce(),
{
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    // Keep `guard` and `tty` alive through post-exit cleanup so a second signal cannot kill `ration`.
    let mut guard = ForegroundSignalGuard::install_before_spawn();
    let mut tty = TtyForegroundGuard::install(&mut cmd);
    let child = cmd.spawn()?;
    let pid = child.id();
    let child_info = sys::read_proc_info(pid);
    let start_time = child_info.map(|p| p.start_time);
    let child_sid = child_info.and_then(|p| (p.sid > 0).then_some(p.sid));
    guard.attach_child(pid, start_time, child_sid);
    on_spawn(pid, start_time, child_sid);

    let (status, tty_killed) = match &mut tty {
        Some(tty) => (tty.wait_child(pid)?, false),
        None => sys::wait_child_without_tty(pid)?,
    };

    // Stop signal forwarding before waiting on teardown so late signals cannot re-send SIGTERM
    // during grace, while keeping handlers installed until cleanup finishes.
    let forwarded_tree = guard.take_forwarded_tree();
    on_child_exited();

    if !tty_killed {
        if ForegroundSignalGuard::received_signal().is_some() {
            if let Some(mut tree) = forwarded_tree {
                tree.unpin_root();
                let unpinned = JobTarget {
                    root_pid: pid,
                    root_start_time: start_time,
                    root_sid: child_sid,
                    pinned: false,
                };
                sys::terminate_job(
                    Some(tree),
                    unpinned,
                    false,
                    Duration::from_millis(3200),
                    None,
                    None,
                );
            } else {
                sys::wait_pgrp_gone(pid, Duration::from_millis(3200));
            }
        } else if matches!(
            status.signal(),
            Some(libc::SIGINT | libc::SIGTERM | libc::SIGHUP)
        ) {
            sys::wait_pgrp_gone(pid, Duration::from_millis(3200));
        }
    }

    let received_sig = ForegroundSignalGuard::received_signal();
    if let Some(unit) = systemd_scope_unit.as_deref() {
        let stop_if_empty = received_sig.is_some() || tty_killed || status.signal().is_some();
        sys::finish_systemd_scope_best_effort(unit, stop_if_empty, env, set_env);
    }

    drop(tty);
    drop(guard);

    let code = status_to_code(status);

    if let Some(sig) = received_sig
        && code == 0
    {
        return Ok(128 + sig);
    }
    if tty_killed && code == 0 {
        return Ok(128 + libc::SIGTERM);
    }
    Ok(code)
}

pub fn prepare_managed(spec: &SpawnSpec<'_>) -> io::Result<PreparedCommand> {
    build_command(spec, true)
}

pub fn spawn_prepared_managed(
    mut prepared: PreparedCommand,
    stdout_path: &Path,
    stderr_path: &Path,
    stderr_preamble: Option<&str>,
) -> io::Result<SpawnedManaged> {
    let out_file = sys::create_private_file(stdout_path, false)?;
    let mut err_file = sys::create_private_file(stderr_path, false)?;
    if let Some(msg) = stderr_preamble {
        let _ = err_file.write_all(msg.as_bytes());
    }

    prepared
        .cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));

    let child = prepared.cmd.spawn()?;
    Ok(SpawnedManaged {
        child,
        systemd_scope_unit: prepared.systemd_scope_unit,
    })
}

pub fn status_to_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}
