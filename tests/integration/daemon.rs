use super::*;

#[test]
fn daemon_auto_exits_when_idle() {
    let env = TestEnv::new("idle");

    // `ration status` must stay read-only and not auto-start a daemon.
    let pre = env.cmd().args(["status", "--json"]).output().unwrap();
    assert!(pre.status.success());
    let pre_snap: Value = serde_json::from_slice(&pre.stdout).unwrap();
    assert_eq!(pre_snap["daemon_pid"], 0);
    assert!(
        !env.sock.exists(),
        "ration status should not auto-start daemon"
    );

    let mut c = env.cmd();
    c.env("RATION_IDLE_SECS", "1");
    let out = c.args(["-q", "--", "true"]).output().unwrap();
    assert!(out.status.success());
    assert!(
        env.sock.exists(),
        "socket should exist right after first job"
    );

    // Wait up to 6s for daemon idle-exit (idle check runs every 1s).
    let deadline = Instant::now() + Duration::from_secs(6);
    while env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon did not clean up socket on idle exit"
        );
        thread::sleep(Duration::from_millis(150));
    }
}

#[test]
fn daemon_exits_when_binary_replaced_and_idle() {
    let env = TestEnv::new("bin-upgrade");
    let exec_dir = ExecDir::new("bin-upgrade");
    let bin_copy = exec_dir.0.join("ration");
    // A hard link, not a copy: on Linux, exec fails with ETXTBSY while another test thread's
    // forked child still holds the copy's write descriptor.
    std::fs::hard_link(&env.bin, &bin_copy).unwrap();

    // Start with idle_secs=0 so normal idle exit is disabled.
    assert!(
        env.cmd_for(&bin_copy)
            .env("RATION_IDLE_SECS", "0")
            .args(["-q", "--", "true"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let st1 = env
        .cmd_for(&bin_copy)
        .env("RATION_IDLE_SECS", "0")
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(
        st1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&st1.stderr)
    );
    let pid1 = serde_json::from_slice::<Value>(&st1.stdout).unwrap()["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(pid1 > 0);

    // Pause prevents exit even after the binary is replaced.
    assert!(
        env.cmd_for(&bin_copy)
            .arg("pause")
            .output()
            .unwrap()
            .status
            .success()
    );
    let tmp_bin = exec_dir.0.join("ration.new");
    std::fs::copy(&env.bin, &tmp_bin).unwrap();
    std::fs::rename(&tmp_bin, &bin_copy).unwrap();

    thread::sleep(Duration::from_millis(2200));
    assert_eq!(
        unsafe { libc::kill(pid1, 0) },
        0,
        "paused daemon exited after binary replacement"
    );

    // Start a running job, then resume; daemon must wait for the job to finish before exiting.
    let job_ready = env.dir.join("upgrade-job.ready");
    let mut fg = env
        .cmd_for(&bin_copy)
        .args([
            "-q",
            "--shell",
            &format!("echo ok > '{}'; sleep 2", job_ready.display()),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(
        env.cmd_for(&bin_copy)
            .arg("resume")
            .output()
            .unwrap()
            .status
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !job_ready.exists() {
        assert!(Instant::now() < deadline, "job never started");
        thread::sleep(Duration::from_millis(15));
    }
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        unsafe { libc::kill(pid1, 0) },
        0,
        "daemon exited while job was still running"
    );
    assert!(fg.wait().unwrap().success());

    // Once idle, the old daemon exits promptly despite idle_secs=0.
    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(pid1, 0) } == 0 || env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "old daemon did not exit after binary replacement once idle"
        );
        thread::sleep(Duration::from_millis(100));
    }

    assert!(
        env.cmd_for(&bin_copy)
            .env("RATION_IDLE_SECS", "10")
            .args(["-q", "--", "true"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let st2 = env
        .cmd_for(&bin_copy)
        .env("RATION_IDLE_SECS", "10")
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(
        st2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&st2.stderr)
    );
    let pid2 = serde_json::from_slice::<Value>(&st2.stdout).unwrap()["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(pid2 > 0);
    assert_ne!(pid1, pid2);
}

#[test]
fn homebrew_upgrade_runs_queued_jobs_and_restarts_when_idle() {
    use std::os::unix::fs::symlink;

    let env = TestEnv::new("brew-upgrade");
    let exec_dir = ExecDir::new("brew-upgrade");
    let v1_dir = exec_dir.0.join("Cellar/ration/0.1.0/bin");
    let v2_dir = exec_dir.0.join("Cellar/ration/0.2.0/bin");
    std::fs::create_dir_all(&v1_dir).unwrap();
    std::fs::create_dir_all(&v2_dir).unwrap();
    std::fs::create_dir_all(exec_dir.0.join("opt")).unwrap();
    std::fs::create_dir_all(exec_dir.0.join("bin")).unwrap();

    let v1_bin = v1_dir.join("ration");
    let v2_bin = v2_dir.join("ration");
    std::fs::hard_link(&env.bin, &v1_bin).unwrap();
    // Copy via a child process so this test runner never holds a write fd to `v2_bin`
    // (preventing ETXTBSY on Linux if another test thread forks concurrently), while
    // still giving `v2_bin` a distinct inode from `v1_bin`.
    assert!(
        Command::new("cp")
            .arg(&env.bin)
            .arg(&v2_bin)
            .status()
            .unwrap()
            .success()
    );

    let opt_link = exec_dir.0.join("opt/ration");
    let bin_link = exec_dir.0.join("bin/ration");
    symlink("../Cellar/ration/0.1.0", &opt_link).unwrap();
    symlink("../Cellar/ration/0.1.0/bin/ration", &bin_link).unwrap();

    let run_brew = |args: &[&str]| {
        env.cmd_for(&bin_link)
            .env("RATION_IDLE_SECS", "0")
            .env("RATION_MAX_CPUS", "1")
            // Override `TestEnv::cmd_for`'s `none` so macOS exercises `_qos` self-re-exec.
            .env("RATION_SHARED_QOS", "auto")
            .args(args)
            .output()
            .unwrap()
    };

    // Start a blocking job so the daemon stays busy across the simulated `brew upgrade`.
    let started_gate = env.dir.join("brew-job1.started");
    let release_gate = env.dir.join("brew-job1.release");
    let blocker = run_brew(&[
        "submit",
        "--id-only",
        "--shell",
        &format!(
            "echo started > '{}'; while [ ! -f '{}' ]; do sleep 0.05; done",
            started_gate.display(),
            release_gate.display()
        ),
    ]);
    assert!(
        blocker.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&blocker.stderr)
    );
    let blocker_id = String::from_utf8(blocker.stdout)
        .unwrap()
        .trim()
        .to_string();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !started_gate.exists() {
        assert!(Instant::now() < deadline, "blocker job never started");
        thread::sleep(Duration::from_millis(20));
    }

    let st1 = run_brew(&["status", "--json"]);
    assert!(st1.status.success());
    let pid1 = serde_json::from_slice::<Value>(&st1.stdout).unwrap()["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(pid1 > 0);

    // Queue a job while the daemon is busy under version 0.1.0.
    let queued = run_brew(&["submit", "--id-only", "--", "echo", "queued-ok"]);
    assert!(
        queued.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&queued.stderr)
    );
    let queued_id = String::from_utf8(queued.stdout).unwrap().trim().to_string();

    // Simulate `brew upgrade ration` (repoint links to 0.2.0 and delete 0.1.0 Cellar dir).
    std::fs::remove_file(&opt_link).unwrap();
    symlink("../Cellar/ration/0.2.0", &opt_link).unwrap();
    std::fs::remove_file(&bin_link).unwrap();
    symlink("../Cellar/ration/0.2.0/bin/ration", &bin_link).unwrap();
    std::fs::remove_dir_all(exec_dir.0.join("Cellar/ration/0.1.0")).unwrap();

    // Submit another job after the old Cellar directory is gone.
    let after = run_brew(&["submit", "--id-only", "--", "echo", "after-upgrade-ok"]);
    assert!(
        after.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&after.stderr)
    );
    let after_id = String::from_utf8(after.stdout).unwrap().trim().to_string();

    // Release the blocker and wait for `pid1` to finish all three jobs, detect the upgrade once
    // idle, and remove `env.sock` before issuing further client calls (so `wait`/`logs` cannot
    // race with `pid1` exiting and auto-start a replacement `RATION_IDLE_SECS=0` daemon first).
    std::fs::write(&release_gate, b"go").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsafe { libc::kill(pid1, 0) } == 0 || env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "old daemon did not finish queued jobs and exit after Homebrew upgrade"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // Running `wait` starts a fresh 0.2.0 daemon and verifies all three persisted jobs succeeded.
    let wait_out = run_brew(&["wait", &blocker_id, &queued_id, &after_id]);
    assert!(
        wait_out.status.success(),
        "wait failed after brew upgrade: stdout={} stderr={}",
        String::from_utf8_lossy(&wait_out.stdout),
        String::from_utf8_lossy(&wait_out.stderr)
    );

    let queued_logs = run_brew(&["logs", &queued_id]);
    assert!(
        queued_logs.status.success()
            && String::from_utf8_lossy(&queued_logs.stdout).contains("queued-ok"),
        "queued logs: stdout={} stderr={}",
        String::from_utf8_lossy(&queued_logs.stdout),
        String::from_utf8_lossy(&queued_logs.stderr)
    );
    let after_logs = run_brew(&["logs", &after_id]);
    assert!(
        after_logs.status.success()
            && String::from_utf8_lossy(&after_logs.stdout).contains("after-upgrade-ok"),
        "after logs: stdout={} stderr={}",
        String::from_utf8_lossy(&after_logs.stdout),
        String::from_utf8_lossy(&after_logs.stderr)
    );

    let st2 = run_brew(&["status", "--json"]);
    assert!(st2.status.success());
    let pid2 = serde_json::from_slice::<Value>(&st2.stdout).unwrap()["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(pid2 > 0);
    assert_ne!(pid1, pid2);

    // Also verify retained-Cellar upgrades (`HOMEBREW_NO_INSTALL_CLEANUP=1`): repointing `opt`
    // to 0.3.0 while leaving `Cellar/ration/0.2.0` on disk still triggers idle exit.
    let v3_dir = exec_dir.0.join("Cellar/ration/0.3.0/bin");
    std::fs::create_dir_all(&v3_dir).unwrap();
    let v3_bin = v3_dir.join("ration");
    assert!(
        Command::new("cp")
            .arg(&env.bin)
            .arg(&v3_bin)
            .status()
            .unwrap()
            .success()
    );
    std::fs::remove_file(&opt_link).unwrap();
    symlink("../Cellar/ration/0.3.0", &opt_link).unwrap();
    std::fs::remove_file(&bin_link).unwrap();
    symlink("../Cellar/ration/0.3.0/bin/ration", &bin_link).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(pid2, 0) } == 0 || env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon did not exit after retained-Cellar Homebrew upgrade once idle"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn daemon_rejects_unknown_wire_fields_with_restart_hint() {
    let env = TestEnv::new("wire-compat");
    assert!(env.run(&["-q", "--", "true"]).status.success());

    // Unknown request fields fail loudly with the daemon version and restart hint.
    let mut stream = std::os::unix::net::UnixStream::connect(&env.sock).unwrap();
    writeln!(stream, r#"{{"op":"status","unknown_future_field":true}}"#).unwrap();
    let mut resp_line = String::new();
    BufReader::new(stream).read_line(&mut resp_line).unwrap();
    let err_resp: Value = serde_json::from_str(resp_line.trim()).unwrap();
    assert_eq!(err_resp["type"], "error", "resp={err_resp}");
    let msg = err_resp["message"].as_str().unwrap();
    assert!(
        msg.contains(env!("CARGO_PKG_VERSION")) && msg.contains("ration daemon stop"),
        "msg={msg}"
    );
}

#[test]
fn security_permissions_and_ssh_host_validation() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("sec");
    let sub = env
        .cmd()
        .args(["submit", "-c", "1", "--json", "--shell", "echo secret_log"])
        .output()
        .unwrap();
    assert!(sub.status.success());
    let id = serde_json::from_slice::<Value>(&sub.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap();

    let wait = env
        .cmd()
        .args(["wait", &id.to_string(), "--timeout", "5"])
        .output()
        .unwrap();
    assert!(wait.status.success());

    // Socket and log files must be 0o600; state/logs dirs must be 0o700.
    let sock_mode = std::fs::metadata(&env.sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        sock_mode, 0o600,
        "socket mode should be 0600, got {sock_mode:o}"
    );

    let logs_dir = env.dir.join("logs");
    let logs_dir_mode = std::fs::metadata(&logs_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        logs_dir_mode, 0o700,
        "logs dir mode should be 0700, got {logs_dir_mode:o}"
    );

    let log_file = logs_dir.join(format!("job-{id}.out"));
    let log_mode = std::fs::metadata(&log_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        log_mode, 0o600,
        "log file mode should be 0600, got {log_mode:o}"
    );

    // SSH option injection via `-H` must be rejected before invoking ssh.
    let bad = env
        .cmd()
        .args(["-H", "-oProxyCommand=echo_pwned", "status"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        err.contains("cannot start with '-'"),
        "expected host validation error, got: {err}"
    );
}

#[test]
fn relative_state_dir_and_config_work_across_daemon_autostart() {
    let env = TestEnv::new("rel");
    let custom_cfg = env.dir.join("c.json");
    std::fs::write(&custom_cfg, r#"{"max_cpus": 3, "default_cpus": 2}"#).unwrap();

    // Run from `env.dir` with purely relative RATION_STATE_DIR and RATION_CONFIG (and no RATION_SOCKET).
    let run_rel = Command::new(&env.bin)
        .current_dir(&env.dir)
        .env("RATION_STATE_DIR", "./s")
        .env("RATION_CONFIG", "./c.json")
        .env_remove("RATION_SOCKET")
        .env_remove("RATION_MAX_CPUS")
        .env_remove("RATION_DEFAULT_CPUS")
        .env_remove("RATION_CPU_POOL")
        .env("RATION_SHARED_QOS", "none")
        .env("RATION_IDLE_SECS", "10")
        .args(["-q", "--", "true"])
        .output()
        .unwrap();
    assert!(
        run_rel.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run_rel.stderr)
    );
    let st = Command::new(&env.bin)
        .current_dir(&env.dir)
        .env("RATION_STATE_DIR", "./s")
        .env("RATION_CONFIG", "./c.json")
        .env_remove("RATION_SOCKET")
        .env_remove("RATION_MAX_CPUS")
        .env_remove("RATION_DEFAULT_CPUS")
        .env_remove("RATION_CPU_POOL")
        .env("RATION_SHARED_QOS", "none")
        .env("RATION_IDLE_SECS", "10")
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let snap: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(
        snap["max_cpus"], 3,
        "daemon should load relative RATION_CONFIG"
    );

    // Socket and daemon.log must live inside `<env.dir>/s/`.
    assert!(env.dir.join("s").join("rationd.sock").exists());
    assert!(env.dir.join("s").join("daemon.log").exists());

    // Stop that relative-state daemon cleanly.
    let stop = Command::new(&env.bin)
        .current_dir(&env.dir)
        .env("RATION_STATE_DIR", "./s")
        .env("RATION_CONFIG", "./c.json")
        .env_remove("RATION_SOCKET")
        .args(["daemon", "stop", "--force"])
        .output()
        .unwrap();
    assert!(stop.status.success());
}

#[test]
fn client_rejects_non_socket_file_at_socket_path() {
    let env = TestEnv::new("sock-squat");
    std::fs::write(&env.sock, "not a socket").unwrap();

    let out = env.cmd().args(["status"]).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("not a Unix socket"),
        "expected non-socket rejection, got: {err}"
    );
    // Must not have deleted the regular file.
    assert!(env.sock.exists());
}

#[test]
fn daemon_stop_closes_socket_before_returning() {
    let env = TestEnv::new("stop-sync");

    assert!(env.run(&["-q", "--", "true"]).status.success());
    let st1 = env.cmd().args(["status", "--json"]).output().unwrap();
    assert!(st1.status.success());
    let pid1 = serde_json::from_slice::<Value>(&st1.stdout).unwrap()["daemon_pid"]
        .as_u64()
        .unwrap();
    assert!(pid1 > 0);

    // Immediately after `daemon stop` returns, the socket must already be unlinked
    // and `daemon status` must report stopped (exit 3) without sleeping.
    let stop = env.cmd().args(["daemon", "stop"]).output().unwrap();
    assert!(stop.status.success());
    assert!(
        !env.sock.exists(),
        "socket should already be unlinked on stop return"
    );

    let dstat = env.cmd().args(["daemon", "status"]).output().unwrap();
    assert_eq!(dstat.status.code(), Some(3));

    // Starting fresh right after stop must spawn a brand-new daemon PID cleanly.
    assert!(env.run(&["-q", "--", "true"]).status.success());
    let st2 = env.cmd().args(["status", "--json"]).output().unwrap();
    assert!(st2.status.success());
    let pid2 = serde_json::from_slice::<Value>(&st2.stdout).unwrap()["daemon_pid"]
        .as_u64()
        .unwrap();
    assert!(pid2 > 0);
    assert_ne!(pid1, pid2);
}

#[test]
fn deleted_socket_and_wiped_state_dir_restore_single_daemon() {
    let env = TestEnv::new("sock-restore");
    let ready = env.dir.join("job1.ready");

    let mut j1 = env
        .cmd()
        .env("RATION_IDLE_SECS", "3")
        .args([
            "-q",
            "--exclusive",
            "--shell",
            &format!("echo ok > '{}'; sleep 1.5", ready.display()),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "first job never started");
        thread::sleep(Duration::from_millis(15));
    }
    let pid1 = serde_json::from_slice::<Value>(&env.run(&["status", "--json"]).stdout).unwrap()
        ["daemon_pid"]
        .as_u64()
        .unwrap();

    // Delete only the socket file; the next client must wait for the owning daemon to restore it
    // instead of starting a second daemon or failing.
    std::fs::remove_file(&env.sock).unwrap();
    let probe = env.run(&["-q", "--", "true"]);
    assert!(
        probe.status.success(),
        "client failed after socket deletion: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let st = env.run(&["status", "--json"]);
    assert!(
        st.status.success(),
        "status failed after socket deletion: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let st_json: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(st_json["daemon_pid"].as_u64().unwrap(), pid1);
    assert!(env.sock.exists(), "owning daemon did not restore socket");
    assert!(j1.wait().unwrap().success());

    // Wipe the entire state directory while a submitted job is running; the daemon recreates
    // its directories, retakes live.lock, rebinds the socket, and keeps tracking the job.
    let job2_ready = env.dir.join("job2.ready");
    let job_id = job_id(&env.run(&[
        "submit",
        "--json",
        "--shell",
        &format!("echo ok > '{}'; sleep 20", job2_ready.display()),
    ]));
    wait_for_file(&job2_ready, "submitted job never started");
    std::fs::remove_dir_all(&env.dir).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon did not restore socket after state dir wipe"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let st2: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st2["daemon_pid"].as_u64().unwrap(), pid1);
    assert!(
        st2["running"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["id"].as_u64() == Some(job_id)),
        "running job lost after state dir wipe: {st2}"
    );
}

#[test]
fn lost_socket_ownership_shuts_down_old_daemon_without_unlinking_foreign_socket() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixListener;

    let env = TestEnv::new("sock-lost");
    let sub_pid_file = env.dir.join("sub.pid");

    assert!(env.run(&["-q", "--", "true"]).status.success());
    let pid1 = serde_json::from_slice::<Value>(&env.run(&["status", "--json"]).stdout).unwrap()
        ["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(pid1 > 0);
    let sub_id = job_id(&env.run(&[
        "submit",
        "--json",
        "--shell",
        &format!(
            "echo $$ > '{0}.tmp'; mv '{0}.tmp' '{0}'; sleep 30",
            sub_pid_file.display()
        ),
    ]));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sub_pid_file.exists() {
        assert!(Instant::now() < deadline, "submitted job never started");
        thread::sleep(Duration::from_millis(15));
    }
    let sub_pid: i32 = std::fs::read_to_string(&sub_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Replace socket_path with a foreign socket; old daemon must force-stop its submitted jobs
    // and exit without removing the foreign socket.
    std::fs::remove_file(&env.sock).unwrap();
    let foreign = UnixListener::bind(&env.sock).unwrap();
    let foreign_meta = std::fs::symlink_metadata(&env.sock).unwrap();

    let deadline = Instant::now() + Duration::from_secs(6);
    while unsafe { libc::kill(pid1, 0) } == 0 {
        assert!(
            Instant::now() < deadline,
            "daemon did not exit after losing socket ownership"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(
        unsafe { libc::kill(sub_pid, 0) },
        0,
        "submitted job was not terminated when daemon lost ownership"
    );
    let after_meta = std::fs::symlink_metadata(&env.sock).unwrap();
    assert_eq!(
        (after_meta.dev(), after_meta.ino()),
        (foreign_meta.dev(), foreign_meta.ino()),
        "old daemon replaced or unlinked the foreign socket"
    );

    drop(foreign);
    std::fs::remove_file(&env.sock).unwrap();
    let w = env.run(&["wait", &sub_id.to_string(), "--json", "--timeout", "5"]);
    assert_eq!(w.status.code(), Some(130));
    assert_eq!(
        serde_json::from_slice::<Value>(&w.stdout).unwrap()["job"]["state"],
        "cancelled"
    );

    // Wipe the entire state dir and immediately start a new daemon before the old one ticks:
    // the old daemon must exit, cancel its job, and leave the new daemon's socket intact.
    let pid2 = serde_json::from_slice::<Value>(&env.run(&["status", "--json"]).stdout).unwrap()
        ["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    let sub2_pid_file = env.dir.join("sub2.pid");
    let _sub2_id = job_id(&env.run(&[
        "submit",
        "--json",
        "--shell",
        &format!(
            "echo $$ > '{0}.tmp'; mv '{0}.tmp' '{0}'; sleep 30",
            sub2_pid_file.display()
        ),
    ]));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sub2_pid_file.exists() {
        assert!(
            Instant::now() < deadline,
            "second submitted job never started"
        );
        thread::sleep(Duration::from_millis(15));
    }
    let sub2_pid: i32 = std::fs::read_to_string(&sub2_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    std::fs::remove_dir_all(&env.dir).unwrap();
    assert!(env.run(&["-q", "--", "true"]).status.success());
    let st3 = env.run(&["status", "--json"]);
    assert!(
        st3.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&st3.stderr)
    );
    let pid3 = serde_json::from_slice::<Value>(&st3.stdout).unwrap()["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(pid3 > 0);
    assert_ne!(pid2, pid3);

    let deadline = Instant::now() + Duration::from_secs(6);
    while unsafe { libc::kill(pid2, 0) } == 0 {
        assert!(
            Instant::now() < deadline,
            "old daemon did not exit after takeover in wiped state dir"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(unsafe { libc::kill(sub2_pid, 0) }, 0);
    let st4: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st4["daemon_pid"].as_i64().unwrap() as i32, pid3);
}

#[test]
fn daemon_stop_rejects_host_and_unknown_flags_without_stopping() {
    let env = TestEnv::new("daemon-stop-args");

    assert!(env.run(&["-q", "--", "true"]).status.success());
    let st1 = env.run(&["status", "--json"]);
    assert!(st1.status.success());
    let pid1 = serde_json::from_slice::<Value>(&st1.stdout).unwrap()["daemon_pid"]
        .as_u64()
        .unwrap();
    assert!(pid1 > 0);

    let with_host = env.run(&["daemon", "stop", "--force", "-H", "dev-server"]);
    assert_eq!(with_host.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&with_host.stderr).contains("local-only"),
        "stderr={}",
        String::from_utf8_lossy(&with_host.stderr)
    );

    let with_unknown = env.run(&["daemon", "stop", "--dry-run"]);
    assert_eq!(with_unknown.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&with_unknown.stderr).contains("unknown flag"),
        "stderr={}",
        String::from_utf8_lossy(&with_unknown.stderr)
    );

    // Neither rejected command may stop the running local daemon.
    let st2 = env.run(&["status", "--json"]);
    assert!(st2.status.success());
    let pid2 = serde_json::from_slice::<Value>(&st2.stdout).unwrap()["daemon_pid"]
        .as_u64()
        .unwrap();
    assert_eq!(pid1, pid2);
}

#[test]
fn wait_does_not_resurrect_force_stopped_daemon() {
    let env = TestEnv::new("wait-no-resurrect");

    let sub = env
        .cmd()
        .args(["submit", "-c", "1", "--json", "--shell", "sleep 10"])
        .output()
        .unwrap();
    assert!(sub.status.success());
    let id = serde_json::from_slice::<Value>(&sub.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap();

    let waiter = env
        .cmd()
        .args(["wait", &id.to_string(), "--timeout", "15"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    thread::sleep(Duration::from_millis(120));

    let stop = env
        .cmd()
        .args(["daemon", "stop", "--force"])
        .output()
        .unwrap();
    assert!(stop.status.success());

    let w_out = waiter.wait_with_output().unwrap();
    assert!(
        !w_out.status.success(),
        "wait must fail when daemon is force-stopped"
    );
    assert!(
        !env.sock.exists(),
        "wait disconnect must NOT resurrect a fresh daemon!"
    );
}

#[test]
fn managed_job_results_and_monotonic_ids_survive_daemon_restart() {
    let env = TestEnv::new("restart-results");
    let ok = job_id(&env.run(&["submit", "--json", "--shell", "echo SUCCESS"]));
    let failed = job_id(&env.run(&["submit", "--json", "--shell", "exit 42"]));
    assert_eq!(env.wait_stdout(ok), "SUCCESS\n");
    assert_eq!(
        env.run(&["wait", &failed.to_string()]).status.code(),
        Some(42)
    );
    assert!(env.run(&["daemon", "stop"]).status.success());

    // Results, exit codes, and logs survive restart, and new job IDs stay monotonic.
    assert_eq!(env.wait_stdout(ok), "SUCCESS\n");
    assert!(env.run(&["wait", &ok.to_string()]).status.success());
    assert_eq!(
        env.run(&["follow", &failed.to_string()]).status.code(),
        Some(42)
    );

    let next = job_id(&env.run(&["submit", "--json", "--shell", "echo second_session"]));
    assert!(
        next > failed,
        "expected job id > {failed} after restart, got {next}"
    );
    assert_eq!(env.wait_stdout(next), "second_session\n");

    let logs_ok = env.run(&["logs", &ok.to_string(), "--json"]);
    assert!(logs_ok.status.success());
    let ok_json: Value = serde_json::from_slice(&logs_ok.stdout).unwrap();
    assert_eq!(ok_json["stdout"].as_str().unwrap().trim(), "SUCCESS");
}

#[test]
fn forced_stop_cancels_submitted_jobs_and_leaves_foreground_running() {
    let env = TestEnv::new("force-stop");
    let fg_ready = env.dir.join("fg.ready");
    let fg_release = env.dir.join("fg.release");
    let sub_pid_file = env.dir.join("sub.pid");

    // Foreground job takes 1/4 CPUs and waits on a release file so it reliably outlives
    // `daemon stop --force` regardless of spawn latency.
    let fg = env
        .cmd()
        .args([
            "-q",
            "-c",
            "1",
            "--shell",
            &format!(
                "echo ready > '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done; echo fg_done",
                fg_ready.display(),
                fg_release.display()
            ),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !fg_ready.exists() {
        assert!(Instant::now() < deadline, "foreground job never started");
        thread::sleep(Duration::from_millis(15));
    }

    // Running submitted job takes the remaining 3/4 CPUs.
    let running_id = job_id(&env.run(&[
        "submit",
        "-c",
        "3",
        "--json",
        "--shell",
        &format!(
            "echo sub_started; echo $$ > '{0}.tmp'; mv '{0}.tmp' '{0}'; sleep 30",
            sub_pid_file.display()
        ),
    ]));
    while !sub_pid_file.exists() {
        assert!(Instant::now() < deadline, "submitted job never started");
        thread::sleep(Duration::from_millis(15));
    }
    let sub_pid: i32 = std::fs::read_to_string(&sub_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Second submitted job stays queued behind the full 4/4 CPU budget.
    let queued_id = job_id(&env.run(&["submit", "-c", "1", "--json", "--", "echo", "never"]));

    let stop = env.run(&["daemon", "stop", "--force"]);
    assert!(
        stop.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let stop_msg = String::from_utf8_lossy(&stop.stdout);
    assert!(
        stop_msg.contains("cancelled 2 submitted jobs")
            && stop_msg.contains("1 foreground job continues untracked"),
        "unexpected stop reply: {stop_msg}"
    );
    assert_ne!(
        unsafe { libc::kill(sub_pid, 0) },
        0,
        "running submitted job (pid {sub_pid}) was not terminated"
    );

    // Release the foreground job so it finishes without the daemon.
    std::fs::write(&fg_release, b"go").unwrap();
    let fg_out = fg.wait_with_output().unwrap();
    assert!(fg_out.status.success());
    assert_eq!(String::from_utf8_lossy(&fg_out.stdout).trim(), "fg_done");

    // After restart, both submitted jobs are recorded as Cancelled and logs remain readable.
    let w1 = env.run(&["wait", &running_id.to_string(), "--json", "--timeout", "5"]);
    assert_eq!(w1.status.code(), Some(130));
    let w1j: Value = serde_json::from_slice(&w1.stdout).unwrap();
    assert_eq!(w1j["finished"], true);
    assert_eq!(w1j["job"]["state"], "cancelled");

    let l1 = env.run(&["logs", &running_id.to_string(), "--json"]);
    assert!(l1.status.success());
    assert!(
        serde_json::from_slice::<Value>(&l1.stdout).unwrap()["stdout"]
            .as_str()
            .unwrap()
            .contains("sub_started")
    );

    let w2 = env.run(&["wait", &queued_id.to_string(), "--json", "--timeout", "5"]);
    assert_eq!(w2.status.code(), Some(130));
    let w2j: Value = serde_json::from_slice(&w2.stdout).unwrap();
    assert_eq!(w2j["job"]["state"], "cancelled");
    assert!(env.run(&["logs", &queued_id.to_string()]).status.success());

    // SIGTERM to the daemon follows the same shutdown path.
    let daemon_pid = serde_json::from_slice::<Value>(&env.run(&["status", "--json"]).stdout)
        .unwrap()["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    let term_pid_file = env.dir.join("term.pid");
    let term_id = job_id(&env.run(&[
        "submit",
        "-c",
        "1",
        "--json",
        "--shell",
        &format!(
            "echo term_started; echo $$ > '{0}.tmp'; mv '{0}.tmp' '{0}'; sleep 30",
            term_pid_file.display()
        ),
    ]));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !term_pid_file.exists() {
        assert!(Instant::now() < deadline, "term job never started");
        thread::sleep(Duration::from_millis(15));
    }
    let term_child_pid: i32 = std::fs::read_to_string(&term_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    unsafe { libc::kill(daemon_pid, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(daemon_pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "daemon did not exit on SIGTERM");
        thread::sleep(Duration::from_millis(20));
    }
    assert_ne!(
        unsafe { libc::kill(term_child_pid, 0) },
        0,
        "SIGTERM did not terminate submitted job"
    );
    let wt = env.run(&["wait", &term_id.to_string(), "--json", "--timeout", "5"]);
    assert_eq!(wt.status.code(), Some(130));
    assert_eq!(
        serde_json::from_slice::<Value>(&wt.stdout).unwrap()["job"]["state"],
        "cancelled"
    );
}

#[test]
fn daemon_sigkill_recovers_running_and_queued_submitted_jobs() {
    let env = TestEnv::new("sigkill-recover");
    let pid_file = env.dir.join("orphan.pid");

    assert!(env.run(&["-q", "--", "true"]).status.success());
    let daemon_pid = serde_json::from_slice::<Value>(&env.run(&["status", "--json"]).stdout)
        .unwrap()["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(daemon_pid > 0);

    let running_id = job_id(&env.run(&[
        "submit",
        "--exclusive",
        "--lock",
        "db",
        "--json",
        "--shell",
        &format!(
            "echo before_crash; echo $$ > '{0}.tmp'; mv '{0}.tmp' '{0}'; sleep 30",
            pid_file.display()
        ),
    ]));
    let summary_path = env.dir.join("logs").join(format!("job-{running_id}.json"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pid_file.exists()
        || !std::fs::read_to_string(&summary_path).is_ok_and(|s| s.contains("\"pid_start_time\""))
    {
        assert!(Instant::now() < deadline, "running job pid never persisted");
        thread::sleep(Duration::from_millis(15));
    }
    let orphan_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let queued_id = job_id(&env.run(&["submit", "-c", "1", "--json", "--", "echo", "never"]));

    unsafe { libc::kill(daemon_pid, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(daemon_pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "daemon did not die on SIGKILL");
        thread::sleep(Duration::from_millis(10));
    }

    // The restarted daemon must terminate the live orphan before scheduling a new exclusive/locked job.
    let probe = env.run(&[
        "-q",
        "--exclusive",
        "--lock",
        "db",
        "--shell",
        &format!("kill -0 {orphan_pid} 2>/dev/null && echo ALIVE || echo DEAD"),
    ]);
    assert!(
        probe.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&probe.stdout), "DEAD\n");
    assert_ne!(
        unsafe { libc::kill(orphan_pid, 0) },
        0,
        "orphan job (pid {orphan_pid}) survived daemon restart"
    );

    let w1 = env.run(&["wait", &running_id.to_string(), "--json", "--timeout", "5"]);
    assert_eq!(w1.status.code(), Some(130));
    let w1j: Value = serde_json::from_slice(&w1.stdout).unwrap();
    assert_eq!(w1j["finished"], true);
    assert_eq!(w1j["job"]["state"], "cancelled");
    assert!(w1j["job"]["exit_code"].is_null());

    let l1 = env.run(&["logs", &running_id.to_string(), "--json"]);
    assert!(l1.status.success());
    let l1j: Value = serde_json::from_slice(&l1.stdout).unwrap();
    assert!(
        l1j["stdout"].as_str().unwrap().contains("before_crash"),
        "l1j={l1j}"
    );

    let w2 = env.run(&["wait", &queued_id.to_string(), "--json", "--timeout", "5"]);
    assert_eq!(w2.status.code(), Some(130));
    let w2j: Value = serde_json::from_slice(&w2.stdout).unwrap();
    assert_eq!(w2j["finished"], true);
    assert_eq!(w2j["job"]["state"], "cancelled");
    assert!(env.run(&["logs", &queued_id.to_string()]).status.success());
}

#[test]
fn daemon_recovery_leaves_unverified_or_reused_pid_alone() {
    use std::os::unix::process::CommandExt;

    let env = TestEnv::new("sigkill-reuse");
    assert!(env.run(&["-q", "--", "true"]).status.success());
    assert!(env.run(&["daemon", "stop"]).status.success());

    // Spawn an unrelated process group leader to stand in for a reused PID.
    let mut bystander_cmd = Command::new("/bin/sleep");
    bystander_cmd.arg("30");
    unsafe {
        bystander_cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut bystander = bystander_cmd.spawn().unwrap();
    let bystander_pid = bystander.id();

    // Also spawn an unrelated leaderless session (intermediate session leader exits, leaving a
    // long-lived sleep with `sid == dead_sid`) to ensure startup recovery never kills by numeric SID.
    let leaderless_out = Command::new("python3")
        .args([
            "-c",
            r#"
import os, subprocess
os.setsid()
sid = os.getpid()
p = subprocess.Popen(["/bin/sleep", "30"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
print(sid, p.pid, flush=True)
"#,
        ])
        .output()
        .unwrap();
    assert!(leaderless_out.status.success());
    let leaderless_parts: Vec<u32> = String::from_utf8_lossy(&leaderless_out.stdout)
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    let (leaderless_sid, leaderless_member_pid) = (leaderless_parts[0], leaderless_parts[1]);

    let logs_dir = env.dir.join("logs");
    // Job 10: old summary format without `pid_start_time`.
    let old_summary = serde_json::json!({
        "id": 10,
        "mode": { "kind": "shared" },
        "effective_cpus": 0,
        "priority": 0,
        "origin": "managed",
        "state": "running",
        "label": "legacy",
        "cwd": "/tmp",
        "cmd": "sleep 30",
        "pid": bystander_pid,
        "submitted_at": 1,
        "started_at": 1
    });
    // Job 11: mismatched `pid_start_time` (PID reuse).
    let reused_summary = serde_json::json!({
        "id": 11,
        "mode": { "kind": "shared" },
        "effective_cpus": 0,
        "priority": 0,
        "origin": "managed",
        "state": "running",
        "label": "reused",
        "cwd": "/tmp",
        "cmd": "sleep 30",
        "pid": bystander_pid,
        "pid_start_time": 1,
        "submitted_at": 1,
        "started_at": 1
    });
    // Job 12: dead root PID matching an unrelated leaderless session's numeric SID.
    let leaderless_summary = serde_json::json!({
        "id": 12,
        "mode": { "kind": "shared" },
        "effective_cpus": 0,
        "priority": 0,
        "origin": "managed",
        "state": "running",
        "label": "leaderless",
        "cwd": "/tmp",
        "cmd": "sleep 30",
        "pid": leaderless_sid,
        "pid_start_time": 1,
        "submitted_at": 1,
        "started_at": 1
    });
    std::fs::write(logs_dir.join("job-10.json"), old_summary.to_string()).unwrap();
    std::fs::write(logs_dir.join("job-11.json"), reused_summary.to_string()).unwrap();
    std::fs::write(logs_dir.join("job-12.json"), leaderless_summary.to_string()).unwrap();

    assert!(env.run(&["-q", "--", "true"]).status.success());
    assert_eq!(
        unsafe { libc::kill(bystander_pid as libc::pid_t, 0) },
        0,
        "daemon signalled a process whose identity could not be verified"
    );
    assert!(
        is_pid_live(leaderless_member_pid as libc::pid_t),
        "daemon killed an unrelated leaderless session during crash recovery"
    );

    for id in [10, 11, 12] {
        let w = env.run(&["wait", &id.to_string(), "--json", "--timeout", "5"]);
        assert_eq!(w.status.code(), Some(1));
        let wj: Value = serde_json::from_slice(&w.stdout).unwrap();
        assert_eq!(wj["finished"], true);
        assert_eq!(wj["job"]["state"], "failed");
        assert!(wj["job"]["exit_code"].is_null());

        let l = env.run(&["logs", &id.to_string(), "--json"]);
        let stderr = serde_json::from_slice::<Value>(&l.stdout).unwrap()["stderr"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            stderr.contains("daemon exited while job was running; final status is unknown"),
            "id={id} stderr={stderr}"
        );
    }

    // A subsequent clean restart must not duplicate the crash notice in stderr.
    assert!(env.run(&["daemon", "stop"]).status.success());
    let l10_again = env.run(&["logs", "10", "--json"]);
    let stderr_again = serde_json::from_slice::<Value>(&l10_again.stdout).unwrap()["stderr"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        stderr_again
            .matches("daemon exited while job was running")
            .count(),
        1,
        "stderr={stderr_again}"
    );

    let _ = bystander.kill();
    let _ = bystander.wait();
    unsafe { libc::kill(leaderless_member_pid as libc::pid_t, libc::SIGKILL) };
}

#[test]
fn job_ids_are_not_reused_after_restart() {
    let env = TestEnv::new("id-reuse");
    // Neither a foreground job nor a job cancelled while queued leaves a log file.
    assert!(env.run(&["-q", "--", "true"]).status.success());
    assert!(env.run(&["pause"]).status.success());
    let cancelled = job_id(&env.run(&["submit", "--json", "--", "true"]));
    assert!(
        env.run(&["cancel", &cancelled.to_string()])
            .status
            .success()
    );
    assert!(env.run(&["clean"]).status.success());
    assert!(env.run(&["daemon", "stop"]).status.success());

    assert!(job_id(&env.run(&["submit", "--json", "--", "true"])) > cancelled);
}

#[test]
fn daemon_start_failure_reports_log_line_promptly() {
    let env = TestEnv::new("start-fail");
    // Block the daemon's logs directory with a regular file so the daemon starts and fails immediately.
    std::fs::write(env.dir.join("logs"), "not a dir").unwrap();
    let t0 = Instant::now();
    let out = env
        .cmd()
        .args(["--exclusive", "--", "true"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "waited too long after daemon exited: {:?}",
        t0.elapsed()
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("is not a directory"),
        "expected daemon.log reason in stderr, got: {err}"
    );
}

#[test]
fn autostarted_daemon_does_not_inherit_caller_fds() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;

    let env = TestEnv::new("daemon-fds");
    let flock_path = env.dir.join("caller.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&flock_path)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) },
        0
    );

    let mut pipe_fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    for fd in pipe_fds {
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    let mut pipe_r = unsafe { std::fs::File::from_raw_fd(pipe_fds[0]) };
    let pipe_w = unsafe { std::fs::File::from_raw_fd(pipe_fds[1]) };
    let pipe_w_raw = pipe_w.as_raw_fd();
    let lock_raw = lock_file.as_raw_fd();

    // First client auto-starts the daemon while holding inheritable fds 3 (pipe) and 9 (flock).
    // The foreground command writes to fd 3 to verify foreground jobs keep inheriting caller fds.
    let mut cmd = env.cmd();
    cmd.args(["-q", "--", "/bin/sh", "-c", "echo from_fg >&3"]);
    unsafe {
        cmd.pre_exec(move || {
            // Move both fds above 20 first so dup2(.., 3) and dup2(.., 9) never collide or no-op.
            let saved_pipe = libc::fcntl(pipe_w_raw, libc::F_DUPFD, 20);
            let saved_lock = libc::fcntl(lock_raw, libc::F_DUPFD, 20);
            if saved_pipe < 0 || saved_lock < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(saved_pipe, 3) < 0 || libc::dup2(saved_lock, 9) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(saved_pipe);
            libc::close(saved_lock);
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    drop(pipe_w);
    drop(lock_file);
    assert!(child.wait().unwrap().success());

    // Daemon must still be alive.
    assert!(env.run(&["daemon", "status"]).status.success());

    // Pipe fd 3 must reach EOF promptly while the daemon stays running.
    let mut buf = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut pfd = libc::pollfd {
            fd: pipe_r.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(200) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, rem) };
        assert!(
            rc > 0,
            "pipe on fd 3 never reached EOF (daemon still holds it)"
        );
        let mut chunk = [0u8; 64];
        let n = pipe_r.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(String::from_utf8_lossy(&buf), "from_fg\n");

    // Lock fd 9 must be released immediately while the daemon stays running.
    let probe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&flock_path)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0,
        "caller flock on fd 9 remained held by auto-started daemon"
    );
}

#[test]
fn explicit_socket_alone_does_not_chmod_parent_or_adopt_its_logs() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("sock-only");
    let shared_dir = env.dir.join("shared");
    let unrelated_logs = shared_dir.join("logs");
    std::fs::create_dir_all(&unrelated_logs).unwrap();
    let unrelated_file = unrelated_logs.join("job-123.out");
    std::fs::write(&unrelated_file, "keep me\n").unwrap();
    std::fs::set_permissions(&shared_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let custom_sock = shared_dir.join("my.sock");
    let run_sock_only = |args: &[&str]| {
        env.cmd()
            .env_remove("RATION_STATE_DIR")
            .env("RATION_SOCKET", &custom_sock)
            .args(args)
            .output()
            .unwrap()
    };

    let sub = run_sock_only(&["submit", "--json", "--", "/bin/echo", "isolated"]);
    let id = job_id(&sub);
    let wait = run_sock_only(&["wait", &id.to_string(), "--timeout", "10"]);
    assert!(wait.status.success());
    assert_eq!(String::from_utf8_lossy(&wait.stdout).trim(), "isolated");

    // Unrelated logs in the socket parent directory are never adopted, while this daemon's logs persist.
    let foreign_logs = run_sock_only(&["logs", "123"]);
    assert!(!foreign_logs.status.success());
    assert!(
        String::from_utf8_lossy(&foreign_logs.stderr).contains("not found"),
        "stderr={}",
        String::from_utf8_lossy(&foreign_logs.stderr)
    );
    let own_logs = run_sock_only(&["logs", &id.to_string()]);
    assert!(own_logs.status.success());
    assert_eq!(String::from_utf8_lossy(&own_logs.stdout).trim(), "isolated");

    let stop = run_sock_only(&["daemon", "stop", "--force"]);
    assert!(stop.status.success());

    let mode = std::fs::metadata(&shared_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o755,
        "socket parent directory permissions were modified"
    );
    assert_eq!(
        std::fs::read_to_string(&unrelated_file).unwrap(),
        "keep me\n"
    );
}

#[test]
fn lease_only_mode_blocks_submit_and_allows_foreground_leases() {
    let env = TestEnv::new("lease-only");

    // Start daemon explicitly in --lease-only mode.
    let mut daemon = env
        .cmd()
        .args(["daemon", "--lease-only"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "lease-only daemon failed to bind socket"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let st_json: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st_json["allow_submit"], false);
    let st_human = String::from_utf8_lossy(&env.run(&["status"]).stdout).into_owned();
    assert!(st_human.contains("lease-only"), "status={st_human}");

    // Foreground runs (including exclusive) still coordinate normally.
    let fg = env.run(&["-q", "--exclusive", "--", "/bin/echo", "fg_ok"]);
    assert!(fg.status.success());
    assert_eq!(String::from_utf8_lossy(&fg.stdout).trim(), "fg_ok");

    // `ration submit` must be rejected cleanly so the daemon never spawns commands.
    let sub = env.run(&["submit", "--", "/bin/echo", "nope"]);
    assert!(!sub.status.success());
    let sub_err = String::from_utf8_lossy(&sub.stderr);
    assert!(sub_err.contains("lease-only"), "stderr={sub_err}");

    assert!(env.run(&["daemon", "stop"]).status.success());
    assert!(daemon.wait().unwrap().success());

    // Also verify RATION_ALLOW_SUBMIT=0 works via auto-start.
    let auto_sub = env
        .cmd()
        .env("RATION_ALLOW_SUBMIT", "0")
        .args(["submit", "--", "/bin/echo", "nope"])
        .output()
        .unwrap();
    assert!(!auto_sub.status.success());
    assert!(
        String::from_utf8_lossy(&auto_sub.stderr).contains("lease-only"),
        "stderr={}",
        String::from_utf8_lossy(&auto_sub.stderr)
    );
}

#[test]
fn lease_only_hardening_rejects_duplicate_startup_unauth_admin_and_foreign_register_pid() {
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;

    let env = TestEnv::new("lease-hardened");

    // 1. If a default daemon is already running, explicit `ration daemon --lease-only` must fail.
    assert!(env.run(&["-q", "--", "true"]).status.success());
    let dup = env.run(&["daemon", "--lease-only"]);
    assert!(!dup.status.success(), "duplicate daemon startup must fail");
    let dup_err = String::from_utf8_lossy(&dup.stderr);
    assert!(
        dup_err.contains("already running") && dup_err.contains("allow_submit=true"),
        "stderr={dup_err}"
    );
    assert!(env.run(&["daemon", "stop"]).status.success());

    // 2. Start explicit `--lease-only` with RATION_IDLE_SECS=1: must not idle-exit and must report lease-only.
    let mut daemon = env
        .cmd()
        .env("RATION_IDLE_SECS", "1")
        .args(["daemon", "--lease-only"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !env.sock.exists() || !env.dir.join("admin.token").exists() {
        assert!(
            Instant::now() < deadline,
            "lease-only daemon never initialized"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let dstat = env.run(&["daemon", "status"]);
    assert!(dstat.status.success());
    assert!(
        String::from_utf8_lossy(&dstat.stdout).contains("mode=lease-only"),
        "stdout={}",
        String::from_utf8_lossy(&dstat.stdout)
    );

    // Wait > 2s past idle_secs=1; explicit --lease-only must stay running.
    thread::sleep(Duration::from_millis(2200));
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "--lease-only daemon unexpectedly idle-exited"
    );

    // 3. Direct socket client WITHOUT admin_token is rejected on admin ops (Shutdown, Pause, SetBudget, Cancel, Logs).
    let send_raw = |json_line: &str| -> Value {
        let mut s = UnixStream::connect(&env.sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        writeln!(s, "{json_line}").unwrap();
        s.flush().unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        serde_json::from_str(line.trim()).unwrap()
    };
    for raw in [
        r#"{"op":"shutdown","force":true}"#,
        r#"{"op":"pause"}"#,
        r#"{"op":"resume"}"#,
        r#"{"op":"set_budget","max_cpus":1}"#,
        r#"{"op":"clean"}"#,
        r#"{"op":"cancel","job_id":1}"#,
        r#"{"op":"logs","job_id":1}"#,
        r#"{"op":"follow","job_id":1}"#,
    ] {
        let resp = send_raw(raw);
        assert_eq!(resp["type"], "error", "raw={raw} resp={resp}");
        assert!(
            resp["message"]
                .as_str()
                .unwrap_or("")
                .contains("lease-only"),
            "raw={raw} resp={resp}"
        );
    }

    // 4. Direct socket client registering an unrelated process group leader (whose parent is not
    //    the connected client process) via RegisterPid must not cause the daemon to kill that bystander.
    let mut bystander_cmd = Command::new("/bin/sleep");
    bystander_cmd.arg("30");
    unsafe {
        bystander_cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut bystander = bystander_cmd.spawn().unwrap();
    let bystander_pid = bystander.id();
    // Connect from a separate Python client process whose PID != bystander's parent PID.
    let spoof = Command::new("python3")
        .args([
            "-c",
            r#"
import json, os, socket, sys, time
sock_path, victim_pid = sys.argv[1], int(sys.argv[2])
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall((json.dumps({
    "op": "acquire",
    "mode": {"kind": "shared", "cpus": 1},
    "label": "spoof",
    "cwd": "/tmp",
    "cmd": "spoof",
    "client_pid": os.getpid(),
}) + "\n").encode())
resp = json.loads(s.makefile("r").readline())
assert resp["type"] == "granted", resp
s.sendall((json.dumps({
    "op": "register_pid",
    "child_pid": victim_pid,
}) + "\n").encode())
time.sleep(0.1)
s.close()
"#,
            env.sock.to_str().unwrap(),
            &bystander_pid.to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        spoof.status.success(),
        "spoof helper failed: {}",
        String::from_utf8_lossy(&spoof.stderr)
    );
    thread::sleep(Duration::from_millis(250));
    assert!(
        bystander.try_wait().unwrap().is_none(),
        "daemon killed unrelated bystander process registered via spoofed RegisterPid"
    );
    let _ = bystander.kill();
    let _ = bystander.wait();

    // 5. Authenticated `ration daemon stop` (which reads admin.token) succeeds and removes admin.token.
    assert!(env.run(&["daemon", "stop"]).status.success());
    assert!(daemon.wait().unwrap().success());
    assert!(!env.dir.join("admin.token").exists());

    // 6. Invalid RATION_ALLOW_SUBMIT must fail closed on both `ration config` and daemon startup.
    let bad_cfg = env
        .cmd()
        .env("RATION_ALLOW_SUBMIT", "disabled")
        .arg("config")
        .output()
        .unwrap();
    assert!(
        !bad_cfg.status.success(),
        "invalid RATION_ALLOW_SUBMIT must fail config"
    );
    let bad_start = env
        .cmd()
        .env("RATION_ALLOW_SUBMIT", "disabled")
        .args(["--exclusive", "--", "true"])
        .output()
        .unwrap();
    assert!(
        !bad_start.status.success(),
        "invalid RATION_ALLOW_SUBMIT must refuse daemon start"
    );
}

#[test]
fn daemon_sigkill_recovery_stops_escaped_pgrp_children() {
    let env = TestEnv::new("sigk-esc");
    let pids_file = env.dir.join("escaped.pids");
    let py_script = escaped_pgrp_python_script(&pids_file, false);

    assert!(env.run(&["-q", "--", "true"]).status.success());
    let daemon_pid = serde_json::from_slice::<Value>(&env.run(&["status", "--json"]).stdout)
        .unwrap()["daemon_pid"]
        .as_i64()
        .unwrap() as i32;
    assert!(daemon_pid > 0);

    let running_id = job_id(&env.run(&[
        "submit",
        "--exclusive",
        "--lock",
        "db",
        "--json",
        "--",
        "python3",
        "-c",
        &py_script,
    ]));
    let summary_path = env.dir.join("logs").join(format!("job-{running_id}.json"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pids_file.exists()
        || !std::fs::read_to_string(&summary_path).is_ok_and(|s| s.contains("\"pid_start_time\""))
    {
        assert!(Instant::now() < deadline, "running job never initialized");
        thread::sleep(Duration::from_millis(15));
    }

    unsafe { libc::kill(daemon_pid, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(daemon_pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "daemon did not die on SIGKILL");
        thread::sleep(Duration::from_millis(10));
    }

    let probe = env.run(&[
        "-q",
        "--exclusive",
        "--lock",
        "db",
        "--shell",
        &all_dead_shell_probe(&pids_file),
    ]);
    assert!(
        probe.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&probe.stdout).trim(), "ALL_DEAD");
}

#[test]
fn malformed_lease_message_tears_down_child_before_releasing_slot() {
    let env = TestEnv::new("lease-malformed");
    assert!(env.run(&["-q", "--", "true"]).status.success());

    let child_pid_file = env.dir.join("child.pid");
    let py = Command::new("python3")
        .args([
            "-c",
            r#"
import json, os, socket, subprocess, sys, time
sock_path, pid_file = sys.argv[1], sys.argv[2]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall((json.dumps({
    "op": "acquire",
    "mode": {"kind": "shared", "cpus": 4},
    "label": "bad-proto",
    "cwd": "/tmp",
    "cmd": "sleep 30",
    "client_pid": os.getpid(),
}) + "\n").encode())
resp = json.loads(s.makefile("r").readline())
assert resp["type"] == "granted", resp
child = subprocess.Popen(["/bin/sleep", "30"], preexec_fn=lambda: os.setpgid(0, 0))
with open(pid_file, "w") as f:
    f.write(str(child.pid))
s.sendall((json.dumps({"op": "register_pid", "child_pid": child.pid}) + "\n").encode())
time.sleep(0.1)
# Send an unexpected/malformed JSON line; daemon must kill the child before releasing the slot.
s.sendall(b'{"op":"not_a_valid_op"}\n')
# Wait for child to be killed and reaped (or timeout).
deadline = time.time() + 5
while time.time() < deadline:
    if child.poll() is not None:
        break
    time.sleep(0.02)
rc = child.poll()
s.close()
if rc is None:
    child.kill()
    child.wait()
    sys.exit(1)
"#,
            env.sock.to_str().unwrap(),
            child_pid_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        py.status.success(),
        "daemon failed to kill child on malformed lease message; stderr={}",
        String::from_utf8_lossy(&py.stderr)
    );
}

#[test]
fn forced_stop_clamps_active_cancel_and_kills_escaped_child() {
    for is_foreground in [false, true] {
        let env = TestEnv::new(if is_foreground {
            "fstop-fg"
        } else {
            "fstop-mg"
        });
        let pids_file = env.dir.join("escaped.pids");
        let py_script = escaped_pgrp_python_script(&pids_file, false);

        let (id, fg_child) = if is_foreground {
            let child = env
                .cmd()
                .args(["-q", "-c", "1", "--", "python3", "-c", &py_script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            wait_for_file(&pids_file, "escaped child never started");
            thread::sleep(Duration::from_millis(80));
            let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
            let running_id = st["running"][0]["id"].as_u64().unwrap();
            (running_id, Some(child))
        } else {
            let id = job_id(&env.run(&[
                "submit", "-c", "1", "--json", "--", "python3", "-c", &py_script,
            ]));
            wait_for_file(&pids_file, "escaped child never started");
            thread::sleep(Duration::from_millis(80));
            (id, None)
        };

        let escaped_pid: libc::pid_t = std::fs::read_to_string(&pids_file)
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();

        // Start a normal 3s cancel, then force-stop the daemon. The daemon owns teardown for both
        // managed and registered foreground jobs, so `daemon stop --force` clamps the grace window
        // and waits for active teardowns to finish killing the escaped child before exiting.
        assert!(env.run(&["cancel", &id.to_string()]).status.success());
        thread::sleep(Duration::from_millis(100));

        let t0 = Instant::now();
        let stop = env.run(&["daemon", "stop", "--force"]);
        assert!(
            stop.status.success(),
            "is_foreground={is_foreground}: stderr={}",
            String::from_utf8_lossy(&stop.stderr)
        );
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "is_foreground={is_foreground}: daemon stop --force took too long: {:?}",
            t0.elapsed()
        );

        if let Some(child) = fg_child {
            let fg_out = child.wait_with_output().unwrap();
            assert!(
                !fg_out.status.success(),
                "foreground job should exit non-zero after cancel"
            );
            assert!(
                !is_pid_live(escaped_pid),
                "escaped foreground child (pid {escaped_pid}) survived daemon stop mid-cancel"
            );
        } else {
            assert!(
                !is_pid_live(escaped_pid),
                "escaped managed child (pid {escaped_pid}) survived daemon stop --force"
            );
            let w = env.run(&["wait", &id.to_string(), "--json", "--timeout", "5"]);
            assert_eq!(w.status.code(), Some(130));
            let wj: Value = serde_json::from_slice(&w.stdout).unwrap();
            assert_eq!(wj["job"]["state"], "cancelled");
        }
    }
}

#[test]
fn daemon_reports_host_load_and_idle_exits() {
    let env = TestEnv::new("daemon-load-idle");

    // 1. Online `status --json` reports valid `host_load` and `RATION_IDLE_SECS=1` still auto-exits.
    let run = env
        .cmd()
        .env("RATION_IDLE_SECS", "1")
        .args(["-q", "--", "true"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(env.sock.exists());

    let st = env
        .cmd()
        .env("RATION_IDLE_SECS", "1")
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&st.stderr)
    );
    let snap: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert!(snap["daemon_pid"].as_u64().unwrap() > 0);
    let load = &snap["host_load"];
    let cpu_total = load["cpu_total"].as_u64().unwrap();
    let cpu_busy = load["cpu_busy"].as_f64().unwrap();
    assert!(cpu_total > 0 && (0.0..=cpu_total as f64).contains(&cpu_busy));
    assert!(load["mem_total_mb"].as_u64().unwrap() > 0);

    let deadline = Instant::now() + Duration::from_secs(6);
    while env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon did not idle-exit with RATION_IDLE_SECS=1"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // 2. With RATION_IDLE_SECS=3, sleep past a 1s housekeeping tick while idle, verify on-demand
    //    live status, then verify idle auto-exit still fires.
    let run2 = env
        .cmd()
        .env("RATION_IDLE_SECS", "3")
        .args(["-q", "--", "true"])
        .output()
        .unwrap();
    assert!(run2.status.success());
    thread::sleep(Duration::from_millis(1300));
    let st2 = env
        .cmd()
        .env("RATION_IDLE_SECS", "3")
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(st2.status.success());
    let snap2: Value = serde_json::from_slice(&st2.stdout).unwrap();
    assert!(snap2["daemon_pid"].as_u64().unwrap() > 0);
    assert!(snap2["host_load"]["cpu_total"].as_u64().unwrap() > 0);

    let deadline = Instant::now() + Duration::from_secs(8);
    while env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon did not idle-exit after status query with RATION_IDLE_SECS=3"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn exclusive_post_drain_avoids_self_warning_and_submit_keeps_stdout_clean() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SpinnerGuard {
        stop: Arc<AtomicBool>,
        handles: Vec<thread::JoinHandle<()>>,
    }

    impl Drop for SpinnerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    let env = TestEnv::new("excl-load-warn");

    assert!(env.run(&["-q", "--", "true"]).status.success());
    let init_snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    let cpu_total = init_snap["host_load"]["cpu_total"].as_u64().unwrap();
    let threshold = (cpu_total as f64 * 0.25)
        .min(4.0)
        .max(cpu_total as f64 * 0.10);
    let burner_threads = ((threshold.ceil() as usize) + 2)
        .min(cpu_total as usize)
        .max(1);

    // Phase 1: An exclusive job that waited for a CPU-heavy `ration` job must not warn about that
    // job's load.
    let py_burner = r#"
import os, sys
stop_path, ready_path, n = sys.argv[1], sys.argv[2], int(sys.argv[3])
pids = []
for _ in range(n):
    pid = os.fork()
    if pid == 0:
        x = 1
        while not os.path.exists(stop_path):
            for _ in range(50000):
                x = (x * 1103515245 + 12345) & 0xFFFFFFFF
        os._exit(0)
    pids.append(pid)
open(ready_path, "w").close()
for pid in pids:
    os.waitpid(pid, 0)
"#;
    let mut attempt = 0;
    let mut warns_about_drained_job = |submit: bool| {
        attempt += 1;
        let ready = env.dir.join(format!("burner{attempt}.ready"));
        let stop = env.dir.join(format!("burner{attempt}.stop"));
        let burner = env.run(&[
            "submit",
            "-c",
            "0",
            "--json",
            "--",
            "python3",
            "-c",
            py_burner,
            stop.to_str().unwrap(),
            ready.to_str().unwrap(),
            &burner_threads.to_string(),
        ]);
        assert!(burner.status.success());
        wait_for_file(&ready, "CPU burner job never started");

        let stderr = if submit {
            let id =
                job_id(&env.run(&["submit", "--exclusive", "--json", "--", "true"])).to_string();
            std::fs::write(&stop, b"stop").unwrap();
            assert!(env.run(&["wait", &id, "--timeout", "10"]).status.success());
            env.run(&["logs", &id, "--stderr"]).stderr
        } else {
            let mut cmd = env.cmd();
            cmd.args(["--exclusive", "--", "echo", "drained_ok"]);
            let handle = thread::spawn(move || cmd.output().unwrap());
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let snap: Value =
                    serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
                if snap["queued"].as_array().is_some_and(|q| !q.is_empty()) {
                    break;
                }
                assert!(Instant::now() < deadline, "exclusive job never queued");
                thread::sleep(Duration::from_millis(20));
            }
            std::fs::write(&stop, b"stop").unwrap();
            let out = handle.join().unwrap();
            assert!(out.status.success());
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "drained_ok");
            out.stderr
        };

        let snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        let busy_after = snap["host_load"]["cpu_busy"].as_f64().unwrap();
        let stderr = String::from_utf8_lossy(&stderr);
        eprintln!("submit={submit} busy_after={busy_after:.2} threshold={threshold:.2}: {stderr}");
        stderr.contains("is busy") && busy_after < threshold
    };
    // Tests running in parallel can make the host busy for a moment and cause a legitimate
    // warning, so this fails only if every attempt warns.
    for submit in [false, true] {
        assert!(
            (0..8).any(|_| !warns_about_drained_job(submit)),
            "exclusive job always warned about the load of the job it waited for (submit={submit})"
        );
    }

    // Phase 2: Spin external (non-ration) load so busy warnings trigger, and verify:
    // - `submit --exclusive --id-only` keeps stdout a bare integer and logs the warning to job stderr
    // - `submit --exclusive --json` keeps stdout valid JSON and logs the warning to job stderr
    // - foreground `--exclusive` prints the warning to stderr, while `-q` suppresses it.
    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(burner_threads);
    for _ in 0..burner_threads {
        let flag = Arc::clone(&stop_flag);
        handles.push(thread::spawn(move || {
            let mut x: u64 = 1;
            while !flag.load(Ordering::Relaxed) {
                for _ in 0..10_000 {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                }
                std::hint::black_box(x);
            }
        }));
    }
    let _spinner_guard = SpinnerGuard {
        stop: stop_flag,
        handles,
    };

    let ext_deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_busy = false;
    while Instant::now() < ext_deadline {
        let snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        if snap["host_load"]["cpu_busy"].as_f64().unwrap_or(0.0) >= threshold {
            saw_busy = true;
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }

    let id_only = env.run(&["submit", "--exclusive", "--id-only", "--", "true"]);
    assert!(
        id_only.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&id_only.stderr)
    );
    let id_stdout = String::from_utf8_lossy(&id_only.stdout);
    let parsed_id: u64 = id_stdout
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("--id-only stdout was not a bare integer ({e}): {id_stdout:?}"));
    assert_eq!(
        id_stdout.lines().count(),
        1,
        "--id-only stdout had extra lines: {id_stdout:?}"
    );
    assert!(
        env.run(&["wait", &parsed_id.to_string(), "--timeout", "10"])
            .status
            .success()
    );
    if saw_busy {
        let id_logs = env.run(&["logs", &parsed_id.to_string(), "--stderr"]);
        assert!(id_logs.status.success());
        let id_err = String::from_utf8_lossy(&id_logs.stderr);
        assert!(
            id_err.contains("[ration] warning:") && id_err.contains("is busy"),
            "expected busy warning in job log for submit --id-only: stderr={id_err}"
        );
    }

    let sub_json = env.run(&["submit", "--exclusive", "--json", "--", "true"]);
    assert!(
        sub_json.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&sub_json.stderr)
    );
    let sub_val: Value = serde_json::from_slice(&sub_json.stdout).unwrap_or_else(|e| {
        panic!(
            "submit --json stdout was not valid JSON ({e}): {:?}",
            String::from_utf8_lossy(&sub_json.stdout)
        )
    });
    let json_id = sub_val["job_id"].as_u64().unwrap();
    assert!(
        env.run(&["wait", &json_id.to_string(), "--timeout", "10"])
            .status
            .success()
    );
    if saw_busy {
        let json_logs = env.run(&["logs", &json_id.to_string(), "--stderr"]);
        assert!(json_logs.status.success());
        let json_err = String::from_utf8_lossy(&json_logs.stderr);
        assert!(
            json_err.contains("[ration] warning:") && json_err.contains("is busy"),
            "expected busy warning in job log for submit --json: stderr={json_err}"
        );
    }

    let fg_warn = env.run(&["--exclusive", "--", "echo", "fg_warn_ok"]);
    assert!(fg_warn.status.success());
    assert_eq!(
        String::from_utf8_lossy(&fg_warn.stdout).trim(),
        "fg_warn_ok"
    );
    let fg_stderr = String::from_utf8_lossy(&fg_warn.stderr);
    if saw_busy {
        assert!(
            fg_stderr.contains("[ration] warning:") && fg_stderr.contains("is busy"),
            "expected busy warning on stderr for foreground --exclusive: stderr={fg_stderr}"
        );
    }

    let fg_quiet = env.run(&["-q", "--exclusive", "--", "echo", "fg_quiet_ok"]);
    assert!(fg_quiet.status.success());
    assert_eq!(
        String::from_utf8_lossy(&fg_quiet.stdout).trim(),
        "fg_quiet_ok"
    );
    assert!(
        !String::from_utf8_lossy(&fg_quiet.stderr).contains("[ration] warning:"),
        "-q must suppress busy warning: stderr={}",
        String::from_utf8_lossy(&fg_quiet.stderr)
    );

    // Phase 2b: A queued `submit --exclusive` (submitted behind a running job while external load
    // is active) must NOT warn at submit time, and MUST prepend the busy warning to its stderr log
    // once dispatched post-drain.
    if saw_busy {
        let q_hold = job_id(&env.run(&["submit", "-c", "1", "--json", "--", "/bin/sleep", "0.25"]));
        let q_sub = env.run(&["submit", "--exclusive", "--id-only", "--", "echo", "QEX_OK"]);
        assert!(q_sub.status.success());
        assert!(
            !String::from_utf8_lossy(&q_sub.stderr).contains("[ration] warning:"),
            "queued submit --exclusive must not warn at submit time: stderr={}",
            String::from_utf8_lossy(&q_sub.stderr)
        );
        let q_sub_id: u64 = String::from_utf8_lossy(&q_sub.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(
            env.run(&[
                "wait",
                &q_hold.to_string(),
                &q_sub_id.to_string(),
                "--timeout",
                "10",
            ])
            .status
            .success()
        );
        let q_logs = env.run(&["logs", &q_sub_id.to_string(), "--stderr"]);
        assert!(q_logs.status.success());
        let q_err = String::from_utf8_lossy(&q_logs.stderr);
        assert!(
            q_err.contains("[ration] warning:") && q_err.contains("is busy"),
            "queued submit --exclusive must log post-drain busy warning to stderr: {q_err}"
        );
    }

    // Phase 3: If external load is busy, verify a full, undrained stderr pipe can NEVER hang a
    // foreground `--exclusive` warning (including when queued behind a predecessor) or monopolize
    // the queue past subsequent jobs.
    if saw_busy {
        use std::os::fd::FromRawFd;

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (rd_fd, wr_fd) = (fds[0], fds[1]);
        unsafe {
            let flags = libc::fcntl(wr_fd, libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(
                libc::fcntl(wr_fd, libc::F_SETFL, flags | libc::O_NONBLOCK),
                0
            );
            let fill = [b'x'; 4096];
            loop {
                let n = libc::write(wr_fd, fill.as_ptr().cast(), fill.len());
                if n <= 0 {
                    break;
                }
            }
            assert_eq!(libc::fcntl(wr_fd, libc::F_SETFL, flags), 0);
        }
        // Keep `rd_file` open and completely undrained for the entire check.
        let _rd_file = unsafe { std::fs::File::from_raw_fd(rd_fd) };
        let wr_file = unsafe { std::fs::File::from_raw_fd(wr_fd) };

        // Queue briefly behind a short predecessor so BOTH `Response::Queued` and the post-drain
        // exclusive warning hit the full, undrained stderr pipe without hanging.
        let _pre = job_id(&env.run(&["submit", "-c", "1", "--json", "--", "/bin/sleep", "0.15"]));
        let start = Instant::now();
        let blocked_out = env
            .cmd()
            .args([
                "--exclusive",
                "--time-limit",
                "1",
                "--",
                "echo",
                "UNBLOCKED_OK",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::from(wr_file))
            .output()
            .unwrap();
        assert!(
            blocked_out.status.success(),
            "exclusive run with full undrained stderr pipe failed (code={:?}, elapsed={:?})",
            blocked_out.status.code(),
            start.elapsed()
        );
        assert_eq!(
            String::from_utf8_lossy(&blocked_out.stdout).trim(),
            "UNBLOCKED_OK"
        );

        // Also verify `submit --exclusive --id-only` cannot hang on a full, undrained stderr pipe.
        let mut sub_fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(sub_fds.as_mut_ptr()) }, 0);
        let (sub_rd, sub_wr) = (sub_fds[0], sub_fds[1]);
        unsafe {
            let flags = libc::fcntl(sub_wr, libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(
                libc::fcntl(sub_wr, libc::F_SETFL, flags | libc::O_NONBLOCK),
                0
            );
            let fill = [b'y'; 4096];
            loop {
                if libc::write(sub_wr, fill.as_ptr().cast(), fill.len()) <= 0 {
                    break;
                }
            }
            assert_eq!(libc::fcntl(sub_wr, libc::F_SETFL, flags), 0);
        }
        let _sub_rd_file = unsafe { std::fs::File::from_raw_fd(sub_rd) };
        let sub_wr_file = unsafe { std::fs::File::from_raw_fd(sub_wr) };
        let sub_blocked = env
            .cmd()
            .args(["submit", "--exclusive", "--id-only", "--", "true"])
            .stdout(Stdio::piped())
            .stderr(Stdio::from(sub_wr_file))
            .output()
            .unwrap();
        assert!(
            sub_blocked.status.success(),
            "submit --exclusive with full stderr pipe failed (code={:?})",
            sub_blocked.status.code()
        );
        let sub_blocked_id: u64 = String::from_utf8_lossy(&sub_blocked.stdout)
            .trim()
            .parse()
            .expect("submit --id-only stdout must remain a bare integer");
        assert!(
            env.run(&["wait", &sub_blocked_id.to_string(), "--timeout", "10"])
                .status
                .success()
        );

        let followup = env.run(&["--max-wait", "1", "--", "echo", "FOLLOWUP_OK"]);
        assert!(
            followup.status.success(),
            "follow-up job stalled after full-stderr exclusive run (code={:?}): stderr={}",
            followup.status.code(),
            String::from_utf8_lossy(&followup.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&followup.stdout).trim(),
            "FOLLOWUP_OK"
        );
    }
}

#[test]
fn exclusive_post_drain_sampling_does_not_consume_max_wait_or_time_limit() {
    let env = TestEnv::new("excl-maxwait");
    assert!(env.run(&["-q", "--", "true"]).status.success());

    // Hold a shared lease blocked on stdin so closing stdin releases it within a few milliseconds.
    let holder_ready = env.dir.join("holder.ready");
    let mut holder = env
        .cmd()
        .args([
            "-q",
            "-c",
            "1",
            "--",
            "python3",
            "-c",
            "import sys; open(sys.argv[1], 'w').close(); sys.stdin.read(1)",
            holder_ready.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let holder_stdin = holder.stdin.take().unwrap();
    wait_for_file(&holder_ready, "shared lease holder never started");

    let start = Instant::now();
    let mut excl_cmd = env.cmd();
    excl_cmd.args(["--exclusive", "--max-wait", "2", "--", "echo", "spawned"]);
    let excl_handle = thread::spawn(move || excl_cmd.output().unwrap());

    // Wait until the exclusive job is queued, then release the holder ~1910ms after launch
    // (< 100ms before the 2s `--max-wait` deadline). Because `Granted` is delivered before
    // post-drain sampling, the job must execute and exit 0 rather than timing out with 124.
    let q_deadline = Instant::now() + Duration::from_millis(1800);
    loop {
        let snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        if snap["queued"].as_array().is_some_and(|q| !q.is_empty()) {
            break;
        }
        assert!(Instant::now() < q_deadline, "exclusive job never queued");
        thread::sleep(Duration::from_millis(10));
    }
    let release_at = start + Duration::from_millis(1910);
    if let Some(rem) = release_at.checked_duration_since(Instant::now()) {
        thread::sleep(rem);
    }
    drop(holder_stdin);
    assert!(holder.wait().unwrap().success());

    let excl_out = excl_handle.join().unwrap();
    assert!(
        excl_out.status.success(),
        "post-drain sampling consumed --max-wait budget (code={:?}): stderr={}",
        excl_out.status.code(),
        String::from_utf8_lossy(&excl_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&excl_out.stdout).trim(), "spawned");

    // Verify the client-side 100ms busy sample does not consume `--time-limit 1` while status
    // polling drives prompt daemon time-limit checks.
    let mut tl_cmd = env.cmd();
    tl_cmd.args([
        "--exclusive",
        "--time-limit",
        "1",
        "--",
        "/bin/sleep",
        "0.93",
    ]);
    let tl_handle = thread::spawn(move || tl_cmd.output().unwrap());
    let poll_end = Instant::now() + Duration::from_millis(1300);
    while Instant::now() < poll_end {
        if tl_handle.is_finished() {
            break;
        }
        let _ = env.run(&["status", "--json"]);
        thread::sleep(Duration::from_millis(40));
    }
    let tl_out = tl_handle.join().unwrap();
    assert!(
        tl_out.status.success(),
        "post-drain sampling consumed --time-limit budget (code={:?}): stderr={}",
        tl_out.status.code(),
        String::from_utf8_lossy(&tl_out.stderr)
    );
}
