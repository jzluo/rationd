use super::*;

#[test]
fn foreground_run_preserves_exit_code_and_env_caps() {
    let env = TestEnv::new("fg");
    let out = env
        .cmd()
        .env("COPIED", "from-caller")
        .args([
            "-c",
            "2",
            "--mem",
            "1G",
            "--env",
            "SET=explicit",
            "-e",
            "COPIED",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            "echo HELD=$RATION_HELD MODE=$RATION_MODE CPUS=$RATION_CPUS MEM=$RATION_MEM_MB SET=$SET COPIED=$COPIED CARGO=$CARGO_BUILD_JOBS RUST_TEST=$RUST_TEST_THREADS NEXTEST=$NEXTEST_TEST_THREADS GO=$GOMAXPROCS CMAKE=$CMAKE_BUILD_PARALLEL_LEVEL OMP=$OMP_NUM_THREADS",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        "HELD=1 MODE=shared CPUS=2 MEM=1024 SET=explicit COPIED=from-caller CARGO=2 RUST_TEST=2 NEXTEST=2 GO=2 CMAKE=2 OMP=2"
    );

    // Unset `-e KEY` is rejected as a usage error.
    assert_eq!(
        env.run(&["--env", "RATION_TEST_UNSET", "--", "true"])
            .status
            .code(),
        Some(2)
    );

    // Non-zero exit code propagates accurately.
    let fail = env
        .cmd()
        .args(["-c", "1", "-q", "--", "/bin/sh", "-c", "exit 42"])
        .status()
        .unwrap();
    assert_eq!(fail.code(), Some(42));
}

#[test]
fn foreground_run_reports_clamped_cpu_request() {
    let env = TestEnv::new("cpu-clamp");

    let clamped = env.run(&["-c", "8", "--shell", "echo CPUS=$RATION_CPUS"]);
    assert!(clamped.status.success());
    assert_eq!(String::from_utf8_lossy(&clamped.stdout).trim(), "CPUS=4");
    let clamp_err = String::from_utf8_lossy(&clamped.stderr);
    assert!(
        clamp_err.contains("8") && clamp_err.contains("4"),
        "expected CPU clamp notice, stderr={clamp_err}"
    );

    let quiet = env.run(&["-c", "8", "-q", "--", "true"]);
    assert!(quiet.status.success());
    assert_eq!(String::from_utf8_lossy(&quiet.stderr), "");

    let exact = env
        .cmd()
        .env("RATION_CPU_QUOTA", "0")
        .args(["-c", "4", "--", "true"])
        .output()
        .unwrap();
    assert!(exact.status.success());
    assert_eq!(String::from_utf8_lossy(&exact.stderr), "");
}

#[test]
fn killed_foreground_client_releases_slots_immediately() {
    let env = TestEnv::new("crash");

    // Take all 4 CPUs with a sleep (redirect stdio so orphaned sleep doesn't keep test pipe open).
    let mut holder = env
        .cmd()
        .args(["-c", "4", "-q", "--", "/bin/sleep", "5"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // Wait until status shows 1 running job.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = env.cmd().args(["status", "--json"]).output().unwrap();
        if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout)
            && v["running"].as_array().map(|a| a.len()).unwrap_or(0) == 1
        {
            break;
        }
        assert!(Instant::now() < deadline, "holder never became running");
        thread::sleep(Duration::from_millis(25));
    }

    // Start a second job that must queue behind holder.
    let waiter = env
        .cmd()
        .args(["-c", "4", "-q", "--", "/bin/echo", "unblocked"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    thread::sleep(Duration::from_millis(100));

    // Hard-kill the holder (SIGKILL) so the closed socket frees slots immediately.
    holder.kill().unwrap();
    let _ = holder.wait();

    let out = waiter.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "unblocked");
}

#[test]
fn default_platform_qos_executes_cleanly() {
    let env = TestEnv::new("qos");
    // Exercise the actual platform default QoS (macOS QoS clamp, Linux `setpriority`).
    let out = env
        .cmd()
        .env("RATION_SHARED_QOS", "auto")
        .args(["-c", "1", "-q", "--", "/bin/echo", "qos_ok"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "qos_ok");
}

#[test]
fn cancel_waits_for_sigterm_ignoring_grandchild_before_releasing_lock() {
    let env = TestEnv::new("cancel-grandchild");
    let pid_file = env.dir.join("grandchild.pid");
    let pid_str = pid_file.display().to_string();

    // Job 1 holds `--lock gpu0`: spawns a grandchild that traps SIGTERM (`trap '' TERM`),
    // records its PID, and sleeps while the outer shell exits quickly on SIGTERM.
    let sub1 = env
        .cmd()
        .args([
            "submit",
            "-c",
            "1",
            "--lock",
            "gpu0",
            "--json",
            "--shell",
            &format!("/bin/sh -c 'trap \"\" TERM; echo $$ > \"{pid_str}\"; sleep 15' & wait"),
        ])
        .output()
        .unwrap();
    assert!(sub1.status.success());
    let id1 = serde_json::from_slice::<Value>(&sub1.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap();

    // Wait until grandchild has written its PID and installed `trap '' TERM`.
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&pid_file)
        .unwrap_or_default()
        .trim()
        .is_empty()
    {
        assert!(Instant::now() < deadline, "grandchild never started");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(80));

    // Job 2 waits on the same `--lock gpu0` and checks that job 1's grandchild has already exited.
    let sub2 = env
        .cmd()
        .args([
            "submit",
            "-c",
            "1",
            "--lock",
            "gpu0",
            "--json",
            "--shell",
            &format!(
                "pid=$(cat \"{pid_str}\"); if kill -0 \"$pid\" 2>/dev/null; then echo GRANDCHILD_ALIVE; exit 1; else echo GRANDCHILD_DEAD; fi"
            ),
        ])
        .output()
        .unwrap();
    assert!(sub2.status.success());
    let id2 = serde_json::from_slice::<Value>(&sub2.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap();

    // Cancel job 1; its lock must stay held until the SIGTERM-ignoring grandchild exits.
    let cancel = env
        .cmd()
        .args(["cancel", &id1.to_string()])
        .output()
        .unwrap();
    assert!(cancel.status.success());

    let w2 = env
        .cmd()
        .args(["wait", &id2.to_string(), "--json", "--timeout", "10"])
        .output()
        .unwrap();
    assert!(w2.status.success());
    let j2: Value = serde_json::from_slice(&w2.stdout).unwrap();
    assert_eq!(j2["job"]["state"], "completed", "job2={j2}");
    assert_eq!(
        j2["stdout_tail"].as_str().unwrap().trim(),
        "GRANDCHILD_DEAD",
        "lock was released while cancelled job's grandchild was still alive!"
    );
}

#[test]
fn foreground_job_can_read_from_the_terminal() {
    let env = TestEnv::new("pty-read");
    // The outer shell reads afterwards to check that it got the terminal back.
    let script = format!(
        "'{}' -q -- /bin/sh -c 'echo READY; read w; echo inner=$w'; read w; echo outer=$w",
        env.bin.display()
    );
    let (mut child, mut pty) = Pty::spawn(env.cmd_for("/bin/sh").args(["-c", &script]));
    pty.expect("READY");
    pty.send("one\n");
    pty.expect("inner=one");
    pty.send("two\n");
    pty.expect("outer=two");
    assert!(child.wait().unwrap().success());
}

#[test]
fn ctrl_z_suspends_a_foreground_job_and_fg_resumes_it() {
    let env = TestEnv::new("pty-ctrl-z");
    let (mut child, mut pty) = Pty::spawn(env.cmd_for("/bin/sh").arg("-i"));
    pty.send(&format!(
        "'{}' -q -- /bin/sh -c 'echo READY; read w; echo got=$w'\n",
        env.bin.display()
    ));
    // The echoed command line has "READY;", the job's output "READY\r".
    pty.expect("READY\r");
    pty.send("\x1a");
    // The shell reports the stopped job, and again echoes its command line on `fg`.
    // Match before `$w` because Ubuntu's `dash` escapes it as `\$w` while macOS `sh` prints `$w`.
    pty.expect("Stopped");
    pty.expect("echo READY; read w; echo got=");
    pty.send("fg\n");
    pty.expect("echo READY; read w; echo got=");
    pty.send("resumed\n");
    pty.expect("got=resumed");
    // Closing the terminal hangs up the shell.
    drop(pty);
    child.wait().unwrap();
}

#[test]
fn signalled_foreground_job_keeps_its_lock_until_descendants_exit() {
    let env = TestEnv::new("fg-sigterm");
    let pid_file = env.dir.join("grandchild.pid");
    let pid_file = pid_file.display();
    let mut first = env
        .cmd()
        .args(["-q", "--lock", "gpu0", "--shell"])
        .arg(format!(
            "/bin/sh -c 'trap \"\" TERM; echo $$ > {pid_file}.tmp; mv {pid_file}.tmp {pid_file}; sleep 15' & wait"
        ))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::path::Path::new(&pid_file.to_string()).exists() {
        assert!(Instant::now() < deadline, "grandchild never started");
        thread::sleep(Duration::from_millis(10));
    }
    let second = job_id(&env.run(&[
        "submit",
        "--json",
        "--lock",
        "gpu0",
        "--shell",
        &format!("kill -0 $(cat {pid_file}) 2>/dev/null && echo ALIVE || echo DEAD"),
    ]));

    unsafe { libc::kill(first.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(first.wait().unwrap().code(), Some(128 + libc::SIGTERM));
    assert_eq!(env.wait_stdout(second), "DEAD\n");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_shared_qos_preserves_dyld_env() {
    use std::os::unix::fs::symlink;

    let env = TestEnv::new("dyld-qos");
    let self_exe = std::env::current_exe().unwrap();
    let self_exe_str = self_exe.to_str().unwrap();

    for qos in ["auto", "background"] {
        assert!(env.run(&["daemon", "stop"]).status.success());
        let out = env
            .cmd()
            .env("RATION_SHARED_QOS", qos)
            .env("DYLD_LIBRARY_PATH", "/custom/lib")
            .env("RATION_TEST_PRINT_DYLD", "1")
            .args([
                "-q",
                "-c",
                "1",
                "--",
                self_exe_str,
                "--exact",
                "dyld_env_helper",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "qos={qos} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("DYLD_LIBRARY_PATH=/custom/lib"),
            "qos={qos} missing DYLD_LIBRARY_PATH in stdout: {stdout}"
        );
    }

    // Invoking through a `cargo` shim symlink must preserve DYLD_* and not re-trigger the shim.
    assert!(env.run(&["daemon", "stop"]).status.success());
    let shim_dir = env.dir.join("shim-bin");
    let real_dir = env.dir.join("real-bin");
    std::fs::create_dir_all(&shim_dir).unwrap();
    std::fs::create_dir_all(&real_dir).unwrap();
    let shim_cargo = shim_dir.join("cargo");
    symlink(&env.bin, &shim_cargo).unwrap();
    symlink(&self_exe, real_dir.join("cargo")).unwrap();
    let combined_path = format!(
        "{}:{}:/usr/bin:/bin",
        shim_dir.display(),
        real_dir.display()
    );
    let out = env
        .cmd_for(&shim_cargo)
        .env("PATH", &combined_path)
        .env("RATION_SHARED_QOS", "background")
        .env("DYLD_LIBRARY_PATH", "/shim/lib")
        .env("RATION_TEST_PRINT_DYLD", "1")
        .args(["build", "--exact", "dyld_env_helper", "--nocapture"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "shim stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("DYLD_LIBRARY_PATH=/shim/lib"),
        "shim missing DYLD_LIBRARY_PATH in stdout: {stdout}"
    );
}

#[test]
fn nested_foreground_run_bypasses_daemon_without_deadlock() {
    let env = TestEnv::new("nested");
    let sub_dir = env.dir.join("sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let sub_canon = std::fs::canonicalize(&sub_dir).unwrap();
    let bin = env.bin.display();
    let sub = sub_dir.display();
    let marker = env.dir.join("should-not-run");

    // Outer shared job holds all 4/4 CPUs and lock `gpu0`.
    // Satisfied `--lock` and matching `-c 4` succeed quietly; mismatched `-c`, `--mem`, and
    // `--time-limit` warn even with `-q`.
    let script = format!(
        "'{bin}' --lock gpu0 --cwd '{sub}' --env INNER_VAR=hello --shell 'echo \"$PWD|$INNER_VAR|$RATION_HELD|$RATION_JOB_ID|$RATION_MODE|$RATION_CPUS\"' && \
         '{bin}' -c 4 -q -- /bin/echo nested_shared_ok && \
         '{bin}' -c 1 --mem 1G --time-limit 5 -q -- /bin/echo nested_warn_ok"
    );
    let out = env
        .cmd()
        .args(["-c", "4", "--lock", "gpu0", "-q", "--shell", &script])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            format!("{}|hello|1|1|shared|4", sub_canon.display()),
            "nested_shared_ok".to_string(),
            "nested_warn_ok".to_string(),
        ]
    );
    let warn_err = String::from_utf8_lossy(&out.stderr);
    assert!(
        warn_err.contains("-c/--cpus")
            && warn_err.contains("--mem")
            && warn_err.contains("--time-limit")
            && warn_err.contains("job #1"),
        "stderr={warn_err}"
    );

    // Unsatisfied `--exclusive`, `--lock`, `--after`, `--after-any` fail with exit 1 without running.
    let marker_s = marker.display();
    for (flags, expected_err) in [
        ("--exclusive", "--exclusive"),
        ("--lock gpu0,db", "--lock db"),
        ("--after 1", "ration wait"),
        ("--after-any 1", "ration wait"),
    ] {
        let fail_script = format!("'{bin}' {flags} -- /usr/bin/touch '{marker_s}'");
        let fail_out = env
            .cmd()
            .args(["-c", "4", "--lock", "gpu0", "-q", "--shell", &fail_script])
            .output()
            .unwrap();
        assert_eq!(fail_out.status.code(), Some(1), "flags={flags}");
        assert!(!marker.exists(), "command must not run for {flags}");
        let err = String::from_utf8_lossy(&fail_out.stderr);
        assert!(
            err.contains("[ration] error:") && err.contains(expected_err) && err.contains("job #"),
            "flags={flags} stderr={err}"
        );
    }

    // Inside an `--exclusive` job, nested `--exclusive` is satisfied with no warning, and exit codes propagate.
    let excl_script = format!("'{bin}' --exclusive -- /bin/sh -c 'echo excl_ok; exit 7'");
    let excl_out = env
        .cmd()
        .args(["--exclusive", "-q", "--shell", &excl_script])
        .output()
        .unwrap();
    assert_eq!(excl_out.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&excl_out.stdout).trim(), "excl_ok");
    assert_eq!(String::from_utf8_lossy(&excl_out.stderr), "");

    // With RATION_HELD=1 and no RATION_JOB_ID, `--exclusive` and `--lock` are treated as unsatisfied.
    for flags in ["--exclusive", "--lock gpu0"] {
        let out = env
            .cmd()
            .env("RATION_HELD", "1")
            .args(flags.split_whitespace().chain(["--", "/usr/bin/touch"]))
            .arg(&marker)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "flags={flags}");
        assert!(!marker.exists(), "command must not run for {flags}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("[ration] error:"),
            "flags={flags} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Only the outer jobs should have been registered with the daemon.
    let status = env.run(&["status", "--json"]);
    assert!(status.status.success());
    let snap: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(snap["recent"].as_array().unwrap().len(), 6);
}

#[test]
fn nested_foreground_run_is_killed_when_outer_job_is_cancelled() {
    let env = TestEnv::new("nested-cancel");
    assert!(env.run(&["-q", "--", "true"]).status.success());
    let pid_file = env.dir.join("inner.pid");
    let marker = env.dir.join("escaped");
    let inner_script = format!(
        "trap '' TERM; echo $$ > '{0}.tmp'; mv '{0}.tmp' '{0}'; sleep 10; echo finished > '{1}'",
        pid_file.display(),
        marker.display()
    );

    let out = env.run(&[
        "--time-limit",
        "1",
        "--",
        env.bin.to_str().unwrap(),
        "--shell",
        &inner_script,
    ]);
    assert!(!out.status.success());
    assert!(
        pid_file.exists(),
        "nested command never started before timeout"
    );
    let inner_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(
        unsafe { libc::kill(inner_pid, 0) },
        0,
        "nested command (pid {inner_pid}) survived outer job cancellation"
    );
    assert!(
        !marker.exists(),
        "nested command survived outer job cancellation and created {}",
        marker.display()
    );
}

#[test]
fn overlong_socket_path_falls_back_for_shared_and_fails_for_exclusive() {
    let env = TestEnv::new("overlong-sock");
    let long_sock = env.dir.join("a".repeat(120)).join("rationd.sock");
    let marker = env.dir.join("exclusive-ran");

    let shared = env
        .cmd()
        .env("RATION_SOCKET", &long_sock)
        .args(["--", "/bin/sh", "-c", "echo ran_shared; exit 7"])
        .output()
        .unwrap();
    assert_eq!(shared.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&shared.stdout).trim(), "ran_shared");
    let shared_err = String::from_utf8_lossy(&shared.stderr);
    assert!(
        shared_err.contains("daemon unavailable") && shared_err.contains("Set RATION_SOCKET"),
        "stderr: {shared_err}"
    );

    let excl = env
        .cmd()
        .env("RATION_SOCKET", &long_sock)
        .args([
            "--exclusive",
            "--",
            "/bin/sh",
            "-c",
            &format!("touch '{}'", marker.display()),
        ])
        .output()
        .unwrap();
    assert_eq!(excl.status.code(), Some(1));
    assert!(
        !marker.exists(),
        "exclusive command must not run when daemon is unavailable"
    );
    let excl_err = String::from_utf8_lossy(&excl.stderr);
    assert!(
        excl_err.contains("Set RATION_SOCKET") && excl_err.contains("in a directory you own"),
        "stderr: {excl_err}"
    );

    // `--time-limit` also fails closed instead of falling back unscheduled.
    let tl = env
        .cmd()
        .env("RATION_SOCKET", &long_sock)
        .args([
            "--time-limit",
            "5",
            "--",
            "/bin/sh",
            "-c",
            &format!("touch '{}'", marker.display()),
        ])
        .output()
        .unwrap();
    assert_eq!(tl.status.code(), Some(1));
    assert!(
        !marker.exists(),
        "--time-limit command must not run when daemon is unavailable"
    );
}

#[test]
fn unscheduled_fallback_sets_job_env_vars_without_held_markers() {
    let env = TestEnv::new("fallback-env");
    let long_sock = env.dir.join("a".repeat(120)).join("rationd.sock");
    let probe = "echo \"HELD=$RATION_HELD JOB=$RATION_JOB_ID MODE=$RATION_MODE CPUS=$RATION_CPUS MEM=$RATION_MEM_MB CARGO=$CARGO_BUILD_JOBS OMP=$OMP_NUM_THREADS\"";

    let sized = env
        .cmd()
        .env("RATION_SOCKET", &long_sock)
        .args(["-c", "2", "--mem", "512M", "--shell", probe])
        .output()
        .unwrap();
    assert!(sized.status.success());
    assert_eq!(
        String::from_utf8_lossy(&sized.stdout).trim(),
        "HELD= JOB= MODE=shared CPUS=2 MEM=512 CARGO=2 OMP=2"
    );

    // Clamps to max_cpus (4) and honors `--no-env-caps`.
    let clamped = env
        .cmd()
        .env("RATION_SOCKET", &long_sock)
        .args(["-c", "8", "--no-env-caps", "--shell", probe])
        .output()
        .unwrap();
    assert!(clamped.status.success());
    assert_eq!(
        String::from_utf8_lossy(&clamped.stdout).trim(),
        "HELD= JOB= MODE=shared CPUS=4 MEM= CARGO= OMP="
    );

    // Default fallback uses max_cpus (4) and injects thread caps when below host_total;
    // explicit `-c 0` omits thread caps and uses host CPUs; default_cpus overrides the default.
    let cfg: Value = serde_json::from_slice(&env.run(&["config"]).stdout).unwrap();
    let host_total = cfg["hardware"]["total_cpus"].as_u64().unwrap();
    let expected_cap = if host_total > 4 { "4" } else { "" };

    let plain = env
        .cmd()
        .env("RATION_SOCKET", &long_sock)
        .args(["--shell", probe])
        .output()
        .unwrap();
    assert!(plain.status.success());
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout).trim(),
        format!("HELD= JOB= MODE=shared CPUS=4 MEM= CARGO={expected_cap} OMP={expected_cap}")
    );

    let unrationed = env
        .cmd()
        .env("RATION_SOCKET", &long_sock)
        .args(["-c", "0", "--shell", probe])
        .output()
        .unwrap();
    assert!(unrationed.status.success());
    assert_eq!(
        String::from_utf8_lossy(&unrationed.stdout).trim(),
        format!("HELD= JOB= MODE=shared CPUS={host_total} MEM= CARGO= OMP=")
    );

    let defaulted = env
        .cmd()
        .env("RATION_SOCKET", &long_sock)
        .env("RATION_DEFAULT_CPUS", "3")
        .args(["--shell", probe])
        .output()
        .unwrap();
    assert!(defaulted.status.success());
    assert_eq!(
        String::from_utf8_lossy(&defaulted.stdout).trim(),
        "HELD= JOB= MODE=shared CPUS=3 MEM= CARGO=3 OMP=3"
    );
}

#[test]
fn stale_ration_held_schedules_new_job_while_live_job_runs_directly() {
    let env = TestEnv::new("stale-held");
    let bin = env.bin.display();

    // Job #1 runs a nested foreground call while live (must run directly and keep job_id=1).
    let live_script = format!("'{bin}' -c 4 -q -- /bin/sh -c 'echo LIVE=$RATION_JOB_ID'");
    let live = env.run(&["-c", "4", "-q", "--shell", &live_script]);
    assert!(
        live.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&live.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&live.stdout).trim(), "LIVE=1");

    // Job #1 is now finished; a call carrying stale RATION_HELD=1 + RATION_JOB_ID=1 + outer
    // OMP_NUM_THREADS=1 must schedule as job #2 and drop the stale outer thread cap.
    let stale = env
        .cmd()
        .env("RATION_HELD", "1")
        .env("RATION_JOB_ID", "1")
        .env("OMP_NUM_THREADS", "1")
        .args([
            "-c",
            "2",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            "echo STALE=$RATION_JOB_ID OMP=$OMP_NUM_THREADS",
        ])
        .output()
        .unwrap();
    assert!(
        stale.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stale.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&stale.stdout).trim(),
        "STALE=2 OMP=2"
    );

    // With no daemon running, stale RATION_HELD=1 + RATION_JOB_ID=1 must start a daemon and schedule as job #3.
    assert!(env.run(&["daemon", "stop"]).status.success());
    let stale_no_daemon = env
        .cmd()
        .env("RATION_HELD", "1")
        .env("RATION_JOB_ID", "1")
        .args([
            "-c",
            "2",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            "echo STALE_ND=$RATION_JOB_ID",
        ])
        .output()
        .unwrap();
    assert!(
        stale_no_daemon.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stale_no_daemon.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&stale_no_daemon.stdout).trim(),
        "STALE_ND=3"
    );

    // Cross-daemon job-ID collision: targeting Daemon B (which has a live job #1) from inside
    // Daemon A's live job #1 must NOT match Daemon B's job #1 via numeric RATION_JOB_ID; it must
    // schedule independently as Daemon B's job #2 and drop Daemon A's OMP_NUM_THREADS=1 cap.
    let env_a = TestEnv::new("stale-held-a");
    let env_b = TestEnv::new("stale-held-b");
    let hold_b = env_b.run(&["submit", "-c", "1", "--id-only", "--", "/bin/sleep", "30"]);
    assert!(hold_b.status.success());
    let hold_b_id = String::from_utf8_lossy(&hold_b.stdout).trim().to_string();
    assert_eq!(hold_b_id, "1");
    let cross_script = format!(
        "echo OUTER=$RATION_JOB_ID; \
         RATION_STATE_DIR='{}' RATION_SOCKET='{}' RATION_CONFIG='{}' \
         '{bin}' -c 2 -q -- /bin/sh -c 'echo CROSS=$RATION_JOB_ID OMP=$OMP_NUM_THREADS'",
        env_b.dir.display(),
        env_b.sock.display(),
        env_b.dir.join("config.json").display(),
    );
    let cross = env_a.run(&["-c", "1", "-q", "--shell", &cross_script]);
    let _ = env_b.run(&["cancel", "1"]);
    assert!(
        cross.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cross.stderr)
    );
    let cross_lines: Vec<&str> = std::str::from_utf8(&cross.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(cross_lines, vec!["OUTER=1", "CROSS=2 OMP=2"]);
}

#[test]
fn ctrl_z_then_cancel_frees_slot_without_fg() {
    let env = TestEnv::new("pty-cz-can");
    let (mut child, mut pty) = Pty::spawn(env.cmd_for("/bin/sh").arg("-i"));
    pty.send(&format!(
        "'{}' -c 4 -- /bin/sh -c 'echo READY; read w; echo got=$w'\n",
        env.bin.display()
    ));
    pty.expect("READY\r");
    pty.send("\x1a");
    pty.expect("Stopped");

    let cancel = env.run(&["cancel", "1"]);
    assert!(
        cancel.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&cancel.stderr)
    );

    // Without running `fg`, the slot must become free and a full-budget job must run immediately.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        if st["running"].as_array().is_some_and(|a| a.is_empty()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "slot still held after cancel: {st}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    let next = env.run(&["-c", "4", "-q", "--", "/bin/echo", "slot_free"]);
    assert!(next.status.success());
    assert_eq!(String::from_utf8_lossy(&next.stdout).trim(), "slot_free");

    drop(pty);
    child.wait().unwrap();
}

#[test]
fn foreground_tty_read_with_redirected_and_piped_stdout() {
    let env = TestEnv::new("pty-stdout");
    let out_file = env.dir.join("out.txt");

    // Redirecting stdout to a file still grants the terminal so `read` succeeds.
    let file_script = format!(
        "'{}' -q -- /bin/sh -c 'echo READY >&2; read x; echo got=$x' > '{}'; echo FILE_DONE >&2",
        env.bin.display(),
        out_file.display()
    );
    let (mut child1, mut pty1) = Pty::spawn(env.cmd_for("/bin/sh").args(["-c", &file_script]));
    pty1.expect("READY");
    pty1.send("hello\n");
    pty1.expect("FILE_DONE");
    assert!(child1.wait().unwrap().success());
    assert_eq!(
        std::fs::read_to_string(&out_file).unwrap().trim(),
        "got=hello"
    );

    // Piping stdout skips tty handoff and fails fast with a clear error when the child reads the tty.
    let pipe_script = format!(
        "'{}' -q -- /bin/sh -c 'read x; echo got=$x' | cat; echo PIPE_DONE",
        env.bin.display()
    );
    let (mut child2, mut pty2) = Pty::spawn(env.cmd_for("/bin/sh").args(["-c", &pipe_script]));
    pty2.expect("the command tried to use the terminal while stdout is piped");
    pty2.expect("PIPE_DONE");
    assert!(child2.wait().unwrap().success());

    let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert!(st["running"].as_array().unwrap().is_empty());
}

#[test]
fn foreground_tty_read_with_redirected_stdin_and_in_background() {
    let env = TestEnv::new("pty-stdin");

    // Redirecting stdin to /dev/null still grants the controlling terminal when stdout is not piped.
    let script = format!(
        "'{}' -q -- /bin/sh -c 'echo READY; read line < /dev/tty; echo got=$line' < /dev/null; read after; echo outer=$after",
        env.bin.display()
    );
    let (mut child, mut pty) = Pty::spawn(env.cmd_for("/bin/sh").args(["-c", &script]));
    pty.expect("READY");
    pty.send("secret\n");
    pty.expect("got=secret");
    pty.send("after_ok\n");
    pty.expect("outer=after_ok");
    assert!(child.wait().unwrap().success());

    // Without terminal foreground control (e.g. backgrounded), a terminal read terminates instead of hanging.
    let (mut bg_shell, mut bg_pty) = Pty::spawn(env.cmd_for("/bin/sh").arg("-i"));
    bg_pty.send(&format!(
        "'{}' -q -- /bin/sh -c 'read line < /dev/tty' < /dev/null & wait %1; echo BG_RC=$?\n",
        env.bin.display()
    ));
    bg_pty.expect("the command tried to use the terminal without foreground control");
    bg_pty.expect("BG_RC=143");
    drop(bg_pty);
    bg_shell.wait().unwrap();

    let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert!(st["running"].as_array().unwrap().is_empty());
}

#[test]
fn cancel_notifies_running_lease_without_registered_pgid_and_still_replies_to_release() {
    let env = TestEnv::new("lease-cancel-proto");
    // Ensure the daemon is running.
    assert!(env.run(&["-q", "--", "true"]).status.success());

    let mut stream = std::os::unix::net::UnixStream::connect(&env.sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());

    writeln!(
        stream,
        r#"{{"op":"acquire","mode":{{"kind":"shared","cpus":1}},"label":"ns","cwd":"/tmp","cmd":"sleep","client_pid":999999}}"#
    )
    .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let granted: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(granted["type"], "granted", "resp={granted}");
    let id = granted["job_id"].as_u64().unwrap();

    // Cancel without ever registering a child PGID (simulating a PID namespace client).
    let cancel_out = env.run(&["cancel", &id.to_string()]);
    assert!(
        cancel_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&cancel_out.stderr)
    );

    line.clear();
    reader.read_line(&mut line).unwrap();
    let notified: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(notified["type"], "cancelled", "resp={notified}");
    assert_eq!(notified["job_id"], id);

    // Daemon must keep the stream open for Release and reply with Cancelled.
    writeln!(stream, r#"{{"op":"release","exit_code":143}}"#).unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    let release_reply: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(release_reply["type"], "cancelled", "resp={release_reply}");

    let snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert!(snap["running"].as_array().unwrap().is_empty());
}

#[test]
fn foreground_cancel_and_sigterm_stop_escaped_pgrp_children_before_releasing_lock() {
    let env = TestEnv::new("fg-escaped");

    // Bystander in the caller's process group must remain untouched across all teardown modes.
    let mut bystander = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    for mode in [
        "cancel",
        "sigterm",
        "double_sigterm",
        "cancel_then_sigterm",
        "cancel_then_sigkill",
    ] {
        let pids_file = env.dir.join(format!("fg-{mode}.pids"));
        let py_script = escaped_pgrp_python_script(&pids_file, true);

        let fg = env
            .cmd()
            .args([
                "-q", "-c", "1", "--lock", "gpu0", "--", "python3", "-c", &py_script,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        wait_for_file(
            &pids_file,
            &format!("mode={mode}: escaped child never started"),
        );
        thread::sleep(Duration::from_millis(80));

        let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        let running_id = st["running"][0]["id"].as_u64().unwrap();

        // Job 2 waits on the same `--lock gpu0` and checks both escaped PIDs are dead.
        let id2 = job_id(&env.run(&[
            "submit",
            "-c",
            "1",
            "--lock",
            "gpu0",
            "--json",
            "--shell",
            &all_dead_shell_probe(&pids_file),
        ]));

        match mode {
            "cancel" => {
                assert!(
                    env.run(&["cancel", &running_id.to_string()])
                        .status
                        .success()
                );
            }
            "sigterm" => {
                unsafe { libc::kill(fg.id() as libc::pid_t, libc::SIGTERM) };
            }
            "double_sigterm" => {
                // First SIGTERM kills the root shell and puts `ration` into its post-exit cleanup
                // wait; a second SIGTERM during that wait must not kill `ration` on SIG_DFL.
                unsafe { libc::kill(fg.id() as libc::pid_t, libc::SIGTERM) };
                thread::sleep(Duration::from_millis(350));
                unsafe { libc::kill(fg.id() as libc::pid_t, libc::SIGTERM) };
            }
            "cancel_then_sigterm" => {
                // Cancel kills the root while the daemon waits out the SIGTERM-ignoring
                // grandchild; a SIGTERM during that grace window must not release the lock early.
                assert!(
                    env.run(&["cancel", &running_id.to_string()])
                        .status
                        .success()
                );
                thread::sleep(Duration::from_millis(350));
                unsafe { libc::kill(fg.id() as libc::pid_t, libc::SIGTERM) };
            }
            "cancel_then_sigkill" => {
                // Even if the foreground `ration` client is SIGKILLed mid-grace, daemon-owned
                // teardown keeps holding the lock until the escaped grandchild is dead.
                assert!(
                    env.run(&["cancel", &running_id.to_string()])
                        .status
                        .success()
                );
                thread::sleep(Duration::from_millis(350));
                unsafe { libc::kill(fg.id() as libc::pid_t, libc::SIGKILL) };
            }
            _ => unreachable!(),
        }

        let fg_out = fg.wait_with_output().unwrap();
        assert!(
            !fg_out.status.success(),
            "mode={mode}: fg should not exit 0"
        );

        let w2 = env.run(&["wait", &id2.to_string(), "--json", "--timeout", "10"]);
        assert!(
            w2.status.success(),
            "mode={mode}: job2 failed: stdout={} stderr={}",
            String::from_utf8_lossy(&w2.stdout),
            String::from_utf8_lossy(&w2.stderr)
        );
        let j2: Value = serde_json::from_slice(&w2.stdout).unwrap();
        assert_eq!(j2["job"]["state"], "completed", "mode={mode}: job2={j2}");
        assert_eq!(
            j2["stdout_tail"].as_str().unwrap().trim(),
            "ALL_DEAD",
            "mode={mode}: lock was released while escaped foreground descendants were still alive"
        );
        assert!(
            bystander.try_wait().unwrap().is_none(),
            "mode={mode}: unrelated sibling in caller process group was killed"
        );
    }

    let _ = bystander.kill();
    let _ = bystander.wait();
}

#[test]
fn foreground_cancel_delivers_sigterm_once_to_trap_handler() {
    let env = TestEnv::new("fg-term-once");
    let ready_file = env.dir.join("ready");
    let count_file = env.dir.join("term_count");
    let ready_str = ready_file.display().to_string();
    let count_str = count_file.display().to_string();

    let py_script = format!(
        r#"
import signal, time
count = 0
done = False
def on_term(_sig, _frame):
    global count, done
    count += 1
    with open({count_str:?}, "w") as f:
        f.write(str(count))
    done = True
signal.signal(signal.SIGTERM, on_term)
with open({ready_str:?}, "w") as f:
    f.write("READY")
while not done:
    time.sleep(0.02)
# Stay alive briefly so any duplicate SIGTERM from a second actor would be observed.
time.sleep(0.4)
with open({count_str:?}, "w") as f:
    f.write(str(count))
"#
    );

    let fg = env
        .cmd()
        .args(["-q", "-c", "1", "--", "python3", "-c", &py_script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    wait_for_file(&ready_file, "job never became ready");
    thread::sleep(Duration::from_millis(80));

    let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    let running_id = st["running"][0]["id"].as_u64().unwrap();
    let id_str = running_id.to_string();
    // Issue two concurrent cancels to ensure neither triggers a duplicate SIGTERM.
    let mut c1 = env.cmd();
    c1.args(["cancel", &id_str]);
    let mut c2 = env.cmd();
    c2.args(["cancel", &id_str]);
    let t1 = thread::spawn(move || c1.output().unwrap());
    let t2 = thread::spawn(move || c2.output().unwrap());
    assert!(t1.join().unwrap().status.success());
    assert!(t2.join().unwrap().status.success());

    let _ = fg.wait_with_output().unwrap();
    let count = std::fs::read_to_string(&count_file).unwrap();
    assert_eq!(
        count.trim(),
        "1",
        "foreground cancel should deliver SIGTERM once, got {count}"
    );

    // Separate-session (`setsid`) worker: root exits immediately on SIGTERM while the `setsid`
    // worker traps SIGTERM for graceful cleanup. Scope cleanup must NOT fire on a populated scope
    // and deliver a second SIGTERM during daemon-owned grace teardown.
    let sid_ready = env.dir.join("sid_ready");
    let sid_count = env.dir.join("sid_term_count");
    let sid_ready_str = sid_ready.display().to_string();
    let sid_count_str = sid_count.display().to_string();
    let sid_script = format!(
        r#"
import os, signal, subprocess, sys, time
worker = r'''
import os, signal, time
os.setsid()
count = 0
done = False
def on_term(_sig, _frame):
    global count, done
    count += 1
    with open({sid_count_str:?}, "w") as f:
        f.write(str(count))
    done = True
signal.signal(signal.SIGTERM, on_term)
with open({sid_ready_str:?}, "w") as f:
    f.write("READY")
while not done:
    time.sleep(0.02)
time.sleep(0.4)
with open({sid_count_str:?}, "w") as f:
    f.write(str(count))
'''
subprocess.Popen([sys.executable, "-c", worker])
time.sleep(30)
"#
    );
    let fg_sid = env
        .cmd()
        .args(["-q", "-c", "1", "--", "python3", "-c", &sid_script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_file(&sid_ready, "setsid worker never became ready");
    thread::sleep(Duration::from_millis(80));
    let st2: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    let sid_id = st2["running"][0]["id"].as_u64().unwrap();
    assert!(env.run(&["cancel", &sid_id.to_string()]).status.success());
    let _ = fg_sid.wait_with_output().unwrap();
    // Wait briefly for daemon grace teardown to finish and worker to flush final count.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let s: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        if s["running"].as_array().unwrap().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let sid_term = std::fs::read_to_string(&sid_count).unwrap();
    assert_eq!(
        sid_term.trim(),
        "1",
        "foreground cancel sent duplicate SIGTERM to setsid worker: count={sid_term}"
    );
}

#[test]
fn ctrl_z_bg_or_mid_cancel_still_terminates_sigterm_ignoring_tty_child() {
    let env = TestEnv::new("pty-cz-cancel-ign");
    for mode in ["ctrl_z_then_cancel", "bg_then_cancel", "cancel_then_ctrl_z"] {
        let (mut child, mut pty) = Pty::spawn(env.cmd_for("/bin/sh").arg("-i"));
        pty.send(&format!(
            "'{}' -c 4 -- /bin/sh -c 'trap \"\" TERM; echo RE\"\"ADY; read w'\n",
            env.bin.display()
        ));
        pty.expect("READY\r");

        let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        let running_id = st["running"][0]["id"].as_u64().unwrap();

        match mode {
            "ctrl_z_then_cancel" => {
                pty.send("\x1a");
                pty.expect("Stopped");
                assert!(
                    env.run(&["cancel", &running_id.to_string()])
                        .status
                        .success()
                );
            }
            "bg_then_cancel" => {
                pty.send("\x1a");
                pty.expect("Stopped");
                pty.send("bg\n");
                thread::sleep(Duration::from_millis(150));
                assert!(
                    env.run(&["cancel", &running_id.to_string()])
                        .status
                        .success()
                );
            }
            "cancel_then_ctrl_z" => {
                assert!(
                    env.run(&["cancel", &running_id.to_string()])
                        .status
                        .success()
                );
                thread::sleep(Duration::from_millis(200));
                // Pressing Ctrl-Z during the 3s grace period must not wedge daemon teardown.
                pty.send("\x1a");
            }
            _ => unreachable!(),
        }

        let deadline = Instant::now() + Duration::from_secs(7);
        loop {
            let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
            if st["running"].as_array().is_some_and(|a| a.is_empty()) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "mode={mode}: SIGTERM-ignoring TTY child never terminated: {st}"
            );
            thread::sleep(Duration::from_millis(50));
        }

        drop(pty);
        child.wait().unwrap();
    }
}

#[test]
fn sigterm_then_sigkill_of_foreground_client_keeps_lock_until_pgrp_exits() {
    let env = TestEnv::new("fg-term-kill");
    let pid_file = env.dir.join("gc.pid");
    let p_str = pid_file.display();
    // Root dies on SIGTERM while a same-PGID grandchild ignores SIGTERM.
    let script = format!(
        "sh -c 'trap \"\" TERM; echo $$ > \"{p_str}.tmp\" && mv \"{p_str}.tmp\" \"{p_str}\"; exec sleep 30' & wait"
    );
    let fg = env
        .cmd()
        .args(["-q", "-c", "1", "--lock", "gpu0", "--shell", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_file(&pid_file, "same-pgrp grandchild never started");
    thread::sleep(Duration::from_millis(80));

    let id2 = job_id(&env.run(&[
        "submit",
        "-c",
        "1",
        "--lock",
        "gpu0",
        "--json",
        "--shell",
        &all_dead_shell_probe(&pid_file),
    ]));

    // SIGTERM kills the root shell; SIGKILLing `ration` mid-grace forces daemon disconnect teardown
    // after the root has already exited.
    unsafe { libc::kill(fg.id() as libc::pid_t, libc::SIGTERM) };
    thread::sleep(Duration::from_millis(350));
    unsafe { libc::kill(fg.id() as libc::pid_t, libc::SIGKILL) };
    let _ = fg.wait_with_output().unwrap();

    let w2 = env.run(&["wait", &id2.to_string(), "--json", "--timeout", "10"]);
    assert!(w2.status.success());
    let j2: Value = serde_json::from_slice(&w2.stdout).unwrap();
    assert_eq!(
        j2["stdout_tail"].as_str().unwrap().trim(),
        "ALL_DEAD",
        "daemon released lock while same-PGID grandchild was still alive"
    );
}

#[test]
fn pty_ctrl_c_allows_graceful_sigint_cleanup_before_releasing_lock() {
    let env = TestEnv::new("pty-int-grace");
    let marker_file = env.dir.join("cleanup.done");
    let m_str = marker_file.display().to_string();
    // Child exits on SIGINT immediately; same-PGID worker traps SIGINT, sleeps 0.5s, and writes
    // the marker (exiting immediately on SIGTERM, so a premature SIGTERM would fail this check).
    let py_script = format!(
        r#"
import os, signal, subprocess, time
worker_code = """
import os, signal, time
def on_int(_s, _f):
    time.sleep(0.5)
    with open({m_str:?}, "w") as f:
        f.write("CLEANUP_OK")
    os._exit(0)
signal.signal(signal.SIGINT, on_int)
print("READY", flush=True)
while True:
    time.sleep(1)
"""
p = subprocess.Popen(["python3", "-c", worker_code])
time.sleep(30)
"#
    );
    let script_path = env.dir.join("int_grace.py");
    std::fs::write(&script_path, py_script).unwrap();

    let (mut child, mut pty) = Pty::spawn(env.cmd_for("/bin/sh").arg("-i"));
    pty.send(&format!(
        "'{}' -c 1 --lock gpu0 -- python3 '{}'; echo FG\"\"_DONE\n",
        env.bin.display(),
        script_path.display()
    ));
    pty.expect("READY\r");
    thread::sleep(Duration::from_millis(80));

    pty.send("\x03");
    pty.expect("FG_DONE\r");

    assert_eq!(
        std::fs::read_to_string(&marker_file).ok().as_deref(),
        Some("CLEANUP_OK"),
        "Ctrl-C cut off same-PGID worker's graceful SIGINT cleanup"
    );

    drop(pty);
    child.wait().unwrap();
}

#[test]
fn ctrl_z_after_trapped_sigint_or_sigterm_suspends_instead_of_killing_job() {
    let env = TestEnv::new("pty-sig-tstp");
    for (sig_name, sig_num) in [("INT", libc::SIGINT), ("TERM", libc::SIGTERM)] {
        let ration_pid_file = env.dir.join(format!("ration-{sig_name}.pid"));
        let done_file = env.dir.join(format!("ration-{sig_name}.done"));
        let p_str = ration_pid_file.display().to_string();
        let d_str = done_file.display().to_string();
        let caught = format!("CAUGHT_{sig_name}");
        // Use a single Python process (no `vfork` loop, which on Ubuntu's `dash` can deadlock
        // in `kernel_clone` if `SIGTSTP` stops the `vfork` child before `execve`).
        let script = format!(
            r#"
import os, signal, time
def on_sig(_s, _f):
    print({caught:?}, flush=True)
signal.signal(signal.SIG{sig_name}, on_sig)
tmp = {p_str:?} + ".tmp"
with open(tmp, "w") as f:
    f.write(str(os.getppid()))
os.replace(tmp, {p_str:?})
print("READY", flush=True)
while not os.path.exists({d_str:?}):
    time.sleep(0.05)
print("DONE", flush=True)
"#
        );
        let script_path = env.dir.join(format!("sig_tstp_{sig_name}.py"));
        std::fs::write(&script_path, script).unwrap();

        let (mut child, mut pty) = Pty::spawn(env.cmd_for("/bin/sh").arg("-i"));
        pty.send(&format!(
            "'{}' -c 1 -- python3 '{}'\n",
            env.bin.display(),
            script_path.display()
        ));
        pty.expect("READY\r");
        wait_for_file(&ration_pid_file, "ration pid file never written");
        let ration_pid: libc::pid_t = std::fs::read_to_string(&ration_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        // Forward signal to ration; child catches and survives it.
        unsafe { libc::kill(ration_pid, sig_num) };
        pty.expect(&format!("CAUGHT_{sig_name}\r"));

        // Ctrl-Z must suspend the job normally, and `fg` must resume it to completion.
        pty.send("\x1a");
        pty.expect("Stopped");

        std::fs::write(&done_file, "ok").unwrap();
        pty.send("fg\n");
        pty.expect("DONE\r");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
            if st["running"].as_array().is_some_and(|a| a.is_empty()) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "sig={sig_name}: resumed job never released its slot: {st}"
            );
            thread::sleep(Duration::from_millis(50));
        }

        drop(pty);
        child.wait().unwrap();
    }
}
