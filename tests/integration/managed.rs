use super::*;

#[test]
fn submit_wait_logs_and_cancel_managed_jobs() {
    let env = TestEnv::new("managed");

    let sub = env
        .cmd()
        .args([
            "submit",
            "-c",
            "2",
            "--json",
            "--shell",
            "echo hello_stdout; echo hello_stderr >&2",
        ])
        .output()
        .unwrap();
    assert!(sub.status.success());
    let sub_json: Value = serde_json::from_slice(&sub.stdout).unwrap();
    let job_id = sub_json["job_id"].as_u64().unwrap();

    let wait = env
        .cmd()
        .args(["wait", &job_id.to_string(), "--json", "--timeout", "10"])
        .output()
        .unwrap();
    assert!(wait.status.success());
    let wait_json: Value = serde_json::from_slice(&wait.stdout).unwrap();
    assert_eq!(wait_json["finished"], true);
    assert_eq!(wait_json["job"]["exit_code"], 0);
    assert!(
        wait_json["stdout_tail"]
            .as_str()
            .unwrap()
            .contains("hello_stdout")
    );
    assert!(
        wait_json["stderr_tail"]
            .as_str()
            .unwrap()
            .contains("hello_stderr")
    );

    let logs = env
        .cmd()
        .args(["logs", &job_id.to_string(), "--json"])
        .output()
        .unwrap();
    assert!(logs.status.success());
    let logs_json: Value = serde_json::from_slice(&logs.stdout).unwrap();
    assert!(
        logs_json["stdout"]
            .as_str()
            .unwrap()
            .contains("hello_stdout")
    );

    let logs_both = env.run(&["logs", &job_id.to_string(), "--stdout", "--stderr"]);
    assert!(logs_both.status.success());
    assert!(String::from_utf8_lossy(&logs_both.stdout).contains("hello_stdout"));
    assert!(String::from_utf8_lossy(&logs_both.stderr).contains("hello_stderr"));

    // Submit a long sleeping managed job and cancel it.
    let sub2 = env
        .cmd()
        .args(["submit", "-c", "2", "--json", "--shell", "sleep 30"])
        .output()
        .unwrap();
    let job2_id = serde_json::from_slice::<Value>(&sub2.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap();

    thread::sleep(Duration::from_millis(150));

    let cancel = env
        .cmd()
        .args(["cancel", &job2_id.to_string()])
        .output()
        .unwrap();
    assert!(cancel.status.success());

    let wait2 = env
        .cmd()
        .args(["wait", &job2_id.to_string(), "--json", "--timeout", "5"])
        .output()
        .unwrap();
    let wait2_json: Value = serde_json::from_slice(&wait2.stdout).unwrap();
    assert_eq!(wait2_json["finished"], true);
    assert_eq!(wait2_json["job"]["state"], "cancelled");
    assert_eq!(wait2_json["job"]["cancel_reason"], "cancelled by user");
}

#[test]
fn multi_id_job_commands_and_single_id_rejections() {
    let env = TestEnv::new("multi-cancel");
    assert!(env.run(&["pause"]).status.success());

    let id1 = job_id(&env.run(&["submit", "--json", "--", "sleep", "30"]));
    let id2 = job_id(&env.run(&["submit", "--json", "--", "sleep", "30"]));
    let id3 = job_id(&env.run(&["submit", "--json", "--", "sleep", "30"]));

    let cancel = env.run(&["cancel", &id1.to_string(), &id2.to_string()]);
    assert!(
        cancel.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cancel.stderr)
    );
    for id in [id1, id2] {
        let w = env.run(&["wait", &id.to_string(), "--json", "--timeout", "5"]);
        let wj: Value = serde_json::from_slice(&w.stdout).unwrap();
        assert_eq!(wj["job"]["state"], "cancelled");
    }

    // Partial failure still cancels valid IDs and exits non-zero.
    let partial = env.run(&["cancel", &id3.to_string(), "999999"]);
    assert_eq!(partial.status.code(), Some(1));
    let w3 = env.run(&["wait", &id3.to_string(), "--json", "--timeout", "5"]);
    let w3j: Value = serde_json::from_slice(&w3.stdout).unwrap();
    assert_eq!(w3j["job"]["state"], "cancelled");

    for sub in ["logs", "follow"] {
        let extra = env.run(&[sub, "1", "2"]);
        assert_eq!(extra.status.code(), Some(2), "sub={sub}");
    }
    for sub in ["cancel", "wait", "logs", "follow", "pause", "resume"] {
        let flag = env.run(&[sub, "--bogus"]);
        assert_eq!(flag.status.code(), Some(2), "sub={sub}");
        assert!(
            String::from_utf8_lossy(&flag.stderr).contains("unknown flag"),
            "sub={sub} stderr={}",
            String::from_utf8_lossy(&flag.stderr)
        );
    }
}

#[test]
fn wait_multiple_ids_reports_headers_and_first_failure() {
    let env = TestEnv::new("multi-wait");
    let ok_id = job_id(&env.run(&["submit", "-c", "1", "--json", "--shell", "echo ok_one"]));
    let fail_id = job_id(&env.run(&[
        "submit",
        "-c",
        "1",
        "--json",
        "--shell",
        "echo fail_two; exit 7",
    ]));

    let w = env.run(&[
        "wait",
        &ok_id.to_string(),
        &fail_id.to_string(),
        "--timeout",
        "10",
    ]);
    assert_eq!(w.status.code(), Some(7));
    let stdout = String::from_utf8_lossy(&w.stdout);
    assert!(
        stdout.contains(&format!("== job #{ok_id}: exit 0 ==")),
        "stdout={stdout:?}"
    );
    assert!(
        stdout.contains(&format!("== job #{fail_id}: exit 7 ==")),
        "stdout={stdout:?}"
    );
    assert!(stdout.contains("ok_one"), "stdout={stdout:?}");
    assert!(stdout.contains("fail_two"), "stdout={stdout:?}");
}

#[test]
fn follow_streams_logs_live_and_clean_prunes_files() {
    let env = TestEnv::new("follow");

    let sub = env
        .cmd()
        .args([
            "submit",
            "-c",
            "1",
            "--json",
            "--shell",
            "echo line1; sleep 0.25; echo line2; echo err1 >&2",
        ])
        .output()
        .unwrap();
    assert!(sub.status.success());
    let id = serde_json::from_slice::<Value>(&sub.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap();

    let follow = env
        .cmd()
        .args(["follow", &id.to_string()])
        .output()
        .unwrap();
    assert!(follow.status.success());
    let out = String::from_utf8_lossy(&follow.stdout);
    let err = String::from_utf8_lossy(&follow.stderr);
    assert!(out.contains("line1") && out.contains("line2"), "out={out}");
    assert!(err.contains("err1"), "err={err}");

    let log_out_path = env.dir.join("logs").join(format!("job-{id}.out"));
    assert!(log_out_path.exists());

    let clean = env.cmd().args(["clean"]).output().unwrap();
    assert!(clean.status.success());
    assert!(!log_out_path.exists(), "clean should remove old job logs");
}

#[test]
fn follow_stops_with_141_when_stdout_closes() {
    let env = TestEnv::new("follow-pipe");
    for script in [
        "i=0; while [ $i -lt 60 ]; do echo line-$i; i=$((i+1)); sleep 0.1; done",
        "echo line-0; sleep 30",
    ] {
        let id = job_id(
            &env.cmd()
                .env("RATION_CPU_QUOTA", "0")
                .args(["submit", "-c", "1", "--json", "--shell", script])
                .output()
                .unwrap(),
        );

        let mut follow = env
            .cmd()
            .args(["follow", &id.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let mut reader = BufReader::new(follow.stdout.take().unwrap());
        let mut first_line = String::new();
        reader.read_line(&mut first_line).unwrap();
        assert!(first_line.starts_with("line-"), "first_line={first_line:?}");

        let t0 = Instant::now();
        drop(reader);

        let out = follow.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(141));
        assert_eq!(String::from_utf8_lossy(&out.stderr), "");
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "follow did not stop promptly after stdout closed: {:?}",
            t0.elapsed()
        );

        let _ = env.run(&["cancel", &id.to_string()]);
    }
}

#[test]
fn submit_resolves_relative_local_cwd_against_caller_dir() {
    let env = TestEnv::new("rel-cwd");
    let sub_dir = env.dir.join("sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let expected = std::fs::canonicalize(&sub_dir).unwrap();

    let sub = env
        .cmd()
        .current_dir(&env.dir)
        .args([
            "submit", "-c", "1", "--cwd", "sub", "--json", "--", "/bin/pwd",
        ])
        .output()
        .unwrap();
    assert!(sub.status.success());
    let id = serde_json::from_slice::<Value>(&sub.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap();

    let w = env
        .cmd()
        .args(["wait", &id.to_string(), "--json", "--timeout", "10"])
        .output()
        .unwrap();
    assert!(w.status.success());
    let wj: Value = serde_json::from_slice(&w.stdout).unwrap();
    assert_eq!(wj["job"]["state"], "completed", "wj={wj}");
    let actual = std::fs::canonicalize(wj["stdout_tail"].as_str().unwrap().trim()).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn submit_fails_when_current_directory_is_deleted_unless_cwd_is_given() {
    let env = TestEnv::new("deleted-cwd");
    let doomed = env.dir.join("doomed");
    std::fs::create_dir(&doomed).unwrap();

    let fail = env
        .cmd_for("/bin/sh")
        .args([
            "-c",
            "cd \"$1\" && rmdir \"$1\" && exec \"$2\" submit -- true",
            "_",
            doomed.to_str().unwrap(),
            env.bin.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!fail.status.success(), "expected failure in deleted cwd");
    let err = String::from_utf8_lossy(&fail.stderr);
    assert!(
        err.contains("working directory") && err.contains("--cwd"),
        "stderr={err}"
    );

    let doomed2 = env.dir.join("doomed2");
    std::fs::create_dir(&doomed2).unwrap();
    let ok = env
        .cmd_for("/bin/sh")
        .args([
            "-c",
            "cd \"$1\" && rmdir \"$1\" && exec \"$2\" submit --cwd \"$3\" --json -- true",
            "_",
            doomed2.to_str().unwrap(),
            env.bin.to_str().unwrap(),
            env.dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
}

#[test]
fn managed_job_runs_with_submitter_environment() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("submit-env");
    let exec_dir = ExecDir::new("submit-env");
    let path_with_tool = |name: &str| {
        let dir = exec_dir.0.join(name);
        std::fs::create_dir(&dir).unwrap();
        let tool = dir.join("mytool");
        std::fs::write(&tool, format!("#!/bin/sh\necho {name}\n")).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        format!("{}:/usr/bin:/bin", dir.display())
    };
    let daemon_path = path_with_tool("daemon");
    let submitter_path = path_with_tool("submitter");
    let started = env
        .cmd()
        .env("PATH", &daemon_path)
        .env("MARKER", "daemon")
        .args(["-q", "--", "true"])
        .output()
        .unwrap();
    assert!(started.status.success());

    // A real environment is tens of kilobytes, so send a large variable too.
    let shell_job = env
        .cmd()
        .env("MARKER", "submitter")
        .env("OMP_NUM_THREADS", "1")
        .env("BIG", "z".repeat(65536))
        .args([
            "submit",
            "--json",
            "-c",
            "2",
            "--env",
            "EXTRA=set",
            "--shell",
        ])
        .arg("echo $MARKER $OMP_NUM_THREADS ${#BIG} $EXTRA")
        .output()
        .unwrap();
    assert_eq!(
        env.wait_stdout(job_id(&shell_job)),
        "submitter 1 65536 set\n"
    );

    let argv_job = env
        .cmd()
        .env("PATH", &submitter_path)
        .args(["submit", "--json", "--", "mytool"])
        .output()
        .unwrap();
    assert_eq!(env.wait_stdout(job_id(&argv_job)), "submitter\n");
}

#[test]
fn submit_from_inside_job_does_not_inherit_parent_thread_caps() {
    let env = TestEnv::new("nested-submit-caps");
    let bin = env.bin.display();

    // Outer job has -c 2 (CARGO_BUILD_JOBS=2); inner submits request -c 8, default shared,
    // `-c 0` unrationed, and --exclusive. None may inherit the outer job's CARGO_BUILD_JOBS=2.
    let script = format!(
        "id1=$('{bin}' submit -c 8 --json -- /bin/sh -c 'echo \"C=$RATION_CPUS J=${{CARGO_BUILD_JOBS:-unset}}\"' | sed -n 's/.*\"job_id\": *\\([0-9]*\\).*/\\1/p')\n\
         id2=$('{bin}' submit --json -- /bin/sh -c 'echo \"C=$RATION_CPUS J=${{CARGO_BUILD_JOBS:-unset}}\"' | sed -n 's/.*\"job_id\": *\\([0-9]*\\).*/\\1/p')\n\
         id3=$('{bin}' submit -c 0 --json -- /bin/sh -c 'echo \"J=${{CARGO_BUILD_JOBS:-unset}}\"' | sed -n 's/.*\"job_id\": *\\([0-9]*\\).*/\\1/p')\n\
         id4=$('{bin}' submit --exclusive --json -- /bin/sh -c 'echo \"C=$RATION_CPUS J=${{CARGO_BUILD_JOBS:-unset}}\"' | sed -n 's/.*\"job_id\": *\\([0-9]*\\).*/\\1/p')\n\
         echo \"$id1 $id2 $id3 $id4\""
    );
    let out = env
        .cmd()
        .env("RATION_MAX_CPUS", "8")
        .args(["-c", "2", "-q", "--shell", &script])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ids: Vec<u64> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(ids.len(), 4);

    let cfg: Value = serde_json::from_slice(&env.run(&["config"]).stdout).unwrap();
    let host_total = cfg["hardware"]["total_cpus"].as_u64().unwrap();
    let expected_budget_j = if host_total > 8 { "8" } else { "unset" };
    assert_eq!(env.wait_stdout(ids[0]).trim(), "C=8 J=8");
    assert_eq!(
        env.wait_stdout(ids[1]).trim(),
        format!("C=8 J={expected_budget_j}")
    );
    assert_eq!(env.wait_stdout(ids[2]).trim(), "J=unset");
    assert_eq!(
        env.wait_stdout(ids[3]).trim(),
        format!("C=8 J={expected_budget_j}")
    );
}

#[test]
fn logs_and_follow_on_foreground_job_return_error() {
    let env = TestEnv::new("fg-logs-err");

    let fg = env.run(&["-q", "--", "/bin/echo", "hi"]);
    assert!(fg.status.success());

    for args in [&["logs", "1"][..], &["follow", "1"][..]] {
        let out = env.run(args);
        assert!(
            !out.status.success(),
            "args={args:?} unexpectedly succeeded"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("job #1 ran in the foreground; its output was not captured"),
            "args={args:?} stderr={err}"
        );
    }
}

#[test]
fn nested_wait_fails_fast_on_deadlock() {
    let env = TestEnv::new("deadlock");
    let bin = env.bin.display();

    // Case 1: parent holds 4/4 CPUs, submits 1-CPU child, then waits on it.
    let cpu_script = format!("'{bin}' submit -c 1 -- true >/dev/null && '{bin}' wait 2");
    let cpu_out = env.run(&["-c", "4", "-q", "--shell", &cpu_script]);
    assert_eq!(cpu_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&cpu_out.stderr)
            .contains("job #2 cannot start until job #1 finishes, and job #1 is waiting for it"),
        "stderr={}",
        String::from_utf8_lossy(&cpu_out.stderr)
    );
    let _ = env.run(&["wait", "2", "--timeout", "5"]);

    // Case 2: `ration follow` from inside a job detects deadlock the same way.
    let follow_script = format!(
        "id=$('{bin}' submit -c 1 --json -- true | sed -n 's/.*\"job_id\": *\\([0-9]*\\).*/\\1/p') && '{bin}' follow \"$id\""
    );
    let follow_out = env.run(&["-c", "4", "-q", "--shell", &follow_script]);
    assert_eq!(follow_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&follow_out.stderr).contains("cannot start until job #"),
        "stderr={}",
        String::from_utf8_lossy(&follow_out.stderr)
    );

    // Non-deadlocking nested submit + wait succeeds when CPUs fit alongside parent.
    let ok_script = format!(
        "id=$('{bin}' submit -c 2 --json -- /bin/echo child_ok | sed -n 's/.*\"job_id\": *\\([0-9]*\\).*/\\1/p') && '{bin}' wait \"$id\""
    );
    let ok_out = env.run(&["-c", "2", "-q", "--shell", &ok_script]);
    assert!(
        ok_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_out.stdout).trim(), "child_ok");
}

#[test]
fn nested_wait_detects_two_parent_mutual_deadlock() {
    let env = TestEnv::new("two-parent-deadlock");
    let bin = env.bin.display();
    assert!(env.run(&["status"]).status.success());

    let p1_ready = env.dir.join("p1_ready");
    let p2_ready = env.dir.join("p2_ready");
    let wait_script = format!(
        "touch '{p1}'; while [ ! -f '{p2}' ]; do sleep 0.02; done; \
         id=$('{bin}' submit -c 2 --json -- /bin/echo child1_ok | sed -n 's/.*\"job_id\": *\\([0-9]*\\).*/\\1/p') && \
         '{bin}' wait \"$id\" --timeout 10",
        p1 = p1_ready.display(),
        p2 = p2_ready.display(),
    );
    let follow_script = format!(
        "touch '{p2}'; while [ ! -f '{p1}' ]; do sleep 0.02; done; \
         id=$('{bin}' submit -c 2 --json -- /bin/echo child2_ok | sed -n 's/.*\"job_id\": *\\([0-9]*\\).*/\\1/p') && \
         '{bin}' follow \"$id\"",
        p1 = p1_ready.display(),
        p2 = p2_ready.display(),
    );

    let start = Instant::now();
    let p1 = env
        .cmd()
        .args(["-c", "2", "-q", "--shell", &wait_script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let p2 = env
        .cmd()
        .args(["-c", "2", "-q", "--shell", &follow_script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let out1 = p1.wait_with_output().unwrap();
    let out2 = p2.wait_with_output().unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "parents did not break deadlock promptly ({:?})",
        start.elapsed()
    );

    let mut deadlock_failures = 0;
    for (label, out, expected_stdout) in
        [("wait", &out1, "child1_ok"), ("follow", &out2, "child2_ok")]
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            assert_eq!(stdout.trim(), expected_stdout, "{label}: stderr={stderr}");
        } else {
            assert_eq!(out.status.code(), Some(1), "{label}: stderr={stderr}");
            assert!(
                stderr.contains("cannot start until job #"),
                "{label}: stderr={stderr}"
            );
            deadlock_failures += 1;
        }
    }
    assert!(
        deadlock_failures >= 1,
        "expected at least one parent to fail with deadlock"
    );
}

#[test]
fn active_waiter_survives_64_dependent_cancellations() {
    let env = TestEnv::new("wait-pin");

    assert!(env.run(&["pause"]).status.success());
    let parent_id = job_id(&env.run(&["submit", "--json", "--shell", "echo parent_out; exit 7"]));

    for i in 0..64 {
        let out = env.run(&[
            "submit",
            "--after",
            &parent_id.to_string(),
            "--",
            "/bin/echo",
            &format!("dep-{i}"),
        ]);
        assert!(
            out.status.success(),
            "failed submitting dep-{i}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let waiter = env
        .cmd()
        .args(["wait", &parent_id.to_string(), "-t", "10"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Give the waiter a moment to register and pin the parent job before resuming.
    thread::sleep(Duration::from_millis(150));
    assert!(env.run(&["resume"]).status.success());

    let out = waiter.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(7),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("parent_out"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn self_wait_and_running_wait_cycle_fail_fast() {
    let env = TestEnv::new("wait-cycles");

    // 1. Self-wait inside a running job must fail fast instead of hanging.
    let self_wait = env.run(&[
        "-q",
        "-c",
        "1",
        "--shell",
        &format!("'{}' wait \"$RATION_JOB_ID\"", env.bin.display()),
    ]);
    assert!(!self_wait.status.success());
    let err = String::from_utf8_lossy(&self_wait.stderr);
    assert!(err.contains("cannot wait for itself"), "stderr={err}");

    // 2. Two running jobs waiting on each other must fail fast when the cycle closes.
    let id_b_file = env.dir.join("id_b");
    let a_waiting = env.dir.join("a_waiting");
    let script_a = format!(
        "while [ ! -f '{}' ]; do sleep 0.05; done; BID=$(cat '{}'); touch '{}'; '{}' wait \"$BID\"",
        id_b_file.display(),
        id_b_file.display(),
        a_waiting.display(),
        env.bin.display()
    );
    let id_a = job_id(&env.run(&["submit", "--json", "-c", "1", "--shell", &script_a]));

    let script_b = format!(
        "while [ ! -f '{}' ]; do sleep 0.05; done; sleep 0.15; '{}' wait {id_a}",
        a_waiting.display(),
        env.bin.display()
    );
    let id_b = job_id(&env.run(&["submit", "--json", "-c", "1", "--shell", &script_b]));
    std::fs::write(&id_b_file, id_b.to_string()).unwrap();

    let wait_b = env.run(&["wait", &id_b.to_string(), "-t", "5"]);
    assert_ne!(
        wait_b.status.code(),
        Some(124),
        "mutual wait cycle timed out instead of failing fast: stderr={}",
        String::from_utf8_lossy(&wait_b.stderr)
    );
    assert!(
        String::from_utf8_lossy(&wait_b.stderr).contains("deadlock"),
        "stderr={}",
        String::from_utf8_lossy(&wait_b.stderr)
    );

    // Once B exits with the deadlock error, A's wait on B finishes cleanly too.
    let wait_a = env.run(&["wait", &id_a.to_string(), "-t", "5"]);
    assert_ne!(wait_a.status.code(), Some(124));
}

#[test]
fn follow_with_devnull_stdout_and_cancel_reason_and_full_logs() {
    let env = TestEnv::new("follow-logs");

    // 1. `ration follow --stderr >/dev/null` must not exit 141 on macOS XNU POLLNVAL.
    let id_err = env.run(&[
        "submit",
        "--id-only",
        "--shell",
        "echo out_ignored; sleep 0.25; echo err_visible >&2",
    ]);
    assert!(id_err.status.success());
    let id_str = String::from_utf8_lossy(&id_err.stdout).trim().to_string();
    let _: u64 = id_str
        .parse()
        .expect("expected bare integer from --id-only");

    let devnull = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .unwrap();
    let fol = env
        .cmd()
        .args(["follow", &id_str, "--stderr"])
        .stdout(Stdio::from(devnull))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        fol.status.success(),
        "follow --stderr >/dev/null failed with {:?}, stderr={}",
        fol.status.code(),
        String::from_utf8_lossy(&fol.stderr)
    );
    assert!(
        String::from_utf8_lossy(&fol.stderr).contains("err_visible"),
        "stderr={}",
        String::from_utf8_lossy(&fol.stderr)
    );

    // 2. `ration follow` on a cancelled job must report the cancel reason and exit 130.
    let id_cancel = env.run(&[
        "submit",
        "--id-only",
        "--time-limit",
        "1",
        "--",
        "sleep",
        "30",
    ]);
    assert!(id_cancel.status.success());
    let id_cancel_str = String::from_utf8_lossy(&id_cancel.stdout)
        .trim()
        .to_string();
    let fol_cancel = env.run(&["follow", &id_cancel_str]);
    assert_eq!(fol_cancel.status.code(), Some(130));
    let cancel_err = String::from_utf8_lossy(&fol_cancel.stderr);
    assert!(
        cancel_err.contains("cancelled: exceeded time limit of 1s"),
        "stderr={cancel_err}"
    );

    // 3. Large >300 KiB log: default `ration logs` truncates, `--full` returns exact complete bytes
    //    with no `...[truncated]...` marker.
    let id_big = env.run(&[
        "submit",
        "--id-only",
        "--",
        "python3",
        "-c",
        "import sys; sys.stdout.write('HEAD_MARKER\\n' + ('x' * 310000) + '\\nTAIL_MARKER\\n')",
    ]);
    assert!(id_big.status.success());
    let id_big_num: u64 = String::from_utf8_lossy(&id_big.stdout)
        .trim()
        .parse()
        .unwrap();
    assert!(
        env.run(&["wait", &id_big_num.to_string(), "--timeout", "10"])
            .status
            .success()
    );

    let trunc = env.run(&["logs", &id_big_num.to_string(), "--stdout"]);
    assert!(trunc.status.success());
    let trunc_s = String::from_utf8_lossy(&trunc.stdout);
    assert!(trunc_s.starts_with("...[truncated]...\n"));
    assert!(!trunc_s.contains("HEAD_MARKER"));

    let full = env.run(&["logs", &id_big_num.to_string(), "--stdout", "--full"]);
    assert!(full.status.success());
    let full_s = String::from_utf8_lossy(&full.stdout);
    assert!(!full_s.contains("...[truncated]..."));
    assert!(full_s.starts_with("HEAD_MARKER\n"));
    assert!(full_s.ends_with("\nTAIL_MARKER\n"));
    assert_eq!(
        full_s.len(),
        "HEAD_MARKER\n".len() + 310_000 + "\nTAIL_MARKER\n".len()
    );
}

#[test]
fn cancel_stops_managed_timeout_escaped_pgrp_pre_orphaned_and_setsid_children() {
    let env = TestEnv::new("cancel-escaped");
    let pids_file = env.dir.join("escaped.pids");
    let p_str = pids_file.display().to_string();

    // Job 1 holds `--lock gpu0` and spawns three kinds of process-group-escaping descendants:
    // 1. A `timeout`-style child calling `os.setpgid(0, 0)` whose own child ignores SIGTERM.
    // 2. A pre-orphaned `setpgid(0, 0)` process whose intermediate parent exited before cancel
    //    (reparented to PID 1, caught via the managed job's `setsid()` session).
    // 3. A child calling `os.setsid()` directly (caught via the pre-signal PPID snapshot).
    let py_script = format!(
        r#"
import os, signal, subprocess, sys, time

pids_file = {p_str:?}

# 1. timeout-style child (new pgrp) -> grandchild ignoring SIGTERM
timeout_code = """
import os, signal, subprocess, time
os.setpgid(0, 0)
gc = subprocess.Popen(
    ["python3", "-c", "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); print('READY', flush=True); time.sleep(30)"],
    stdout=subprocess.PIPE,
    text=True,
)
assert gc.stdout.readline().strip() == "READY"
print(os.getpid(), gc.pid, flush=True)
time.sleep(30)
"""
p_timeout = subprocess.Popen(["python3", "-c", timeout_code], stdout=subprocess.PIPE, text=True)
t_pid, gc_pid = p_timeout.stdout.readline().split()

# 2. Pre-orphaned setpgid child (intermediate subshell exits immediately -> ppid becomes 1)
orphan_code = """
import os, subprocess
child = subprocess.Popen(
    ["python3", "-c", "import time; time.sleep(30)"],
    preexec_fn=lambda: os.setpgid(0, 0),
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
print(child.pid, flush=True)
"""
orphan_pid = subprocess.check_output(["python3", "-c", orphan_code], text=True).strip()

# 3. setsid() child (new pgrp AND new session, still attached to us by ppid)
setsid_code = """
import os, signal, time
os.setsid()
signal.signal(signal.SIGTERM, signal.SIG_IGN)
print(os.getpid(), flush=True)
time.sleep(30)
"""
p_setsid = subprocess.Popen(["python3", "-c", setsid_code], stdout=subprocess.PIPE, text=True)
s_pid = p_setsid.stdout.readline().strip()

tmp = pids_file + ".tmp"
with open(tmp, "w") as f:
    f.write(f"{{t_pid}} {{gc_pid}} {{orphan_pid}} {{s_pid}}\n")
os.replace(tmp, pids_file)
time.sleep(30)
"#
    );

    let id1 = job_id(&env.run(&[
        "submit", "-c", "1", "--lock", "gpu0", "--json", "--", "python3", "-c", &py_script,
    ]));

    wait_for_file(&pids_file, "escaped children never started");
    thread::sleep(Duration::from_millis(80));

    // Job 2 waits on `--lock gpu0` and verifies every escaped PID is already dead before running.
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

    // Double cancel must be idempotent and must not release the lock before teardown finishes.
    assert!(env.run(&["cancel", &id1.to_string()]).status.success());
    assert!(env.run(&["cancel", &id1.to_string()]).status.success());

    let w2 = env.run(&["wait", &id2.to_string(), "--json", "--timeout", "10"]);
    assert!(
        w2.status.success(),
        "job2 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&w2.stdout),
        String::from_utf8_lossy(&w2.stderr)
    );
    let j2: Value = serde_json::from_slice(&w2.stdout).unwrap();
    assert_eq!(j2["job"]["state"], "completed", "job2={j2}");
    assert_eq!(
        j2["stdout_tail"].as_str().unwrap().trim(),
        "ALL_DEAD",
        "lock was released while escaped descendants were still alive"
    );

    let w1 = env.run(&["wait", &id1.to_string(), "--json", "--timeout", "5"]);
    let j1: Value = serde_json::from_slice(&w1.stdout).unwrap();
    assert_eq!(j1["job"]["state"], "cancelled", "job1={j1}");
}

#[test]
fn cancel_stops_managed_job_running_real_timeout() {
    let has_timeout = Command::new("timeout")
        .args(["1", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !has_timeout {
        if cfg!(target_os = "linux") {
            panic!("expected `timeout` binary on Linux");
        }
        return;
    }
    let env = TestEnv::new("managed-timeout");
    let pid_file = env.dir.join("sleep.pid");
    let pgid_file = env.dir.join("pgids.txt");
    let p_str = pid_file.display().to_string();
    let g_str = pgid_file.display().to_string();
    // Trailing `; true` prevents bash from exec-optimizing `timeout` into the job's root PGID.
    let script = format!(
        "root_pgid=$(ps -o pgid= -p $$ | tr -d ' '); \
         timeout 60 sh -c 'child_pgid=$(ps -o pgid= -p $$ | tr -d \" \"); \
         echo \"'\"$root_pgid\"' $child_pgid\" > \"{g_str}.tmp\" && mv \"{g_str}.tmp\" \"{g_str}\"; \
         echo $$ > \"{p_str}.tmp\" && mv \"{p_str}.tmp\" \"{p_str}\" && exec sleep 60'; true"
    );
    let id1 = job_id(&env.run(&[
        "submit", "-c", "1", "--lock", "gpu0", "--json", "--shell", &script,
    ]));
    wait_for_file(&pid_file, "timeout child never started");
    let pgids: Vec<String> = std::fs::read_to_string(&pgid_file)
        .unwrap()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    assert_eq!(pgids.len(), 2, "pgids={pgids:?}");
    assert_ne!(
        pgids[0], pgids[1],
        "timeout did not move its child into a separate process group"
    );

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
    assert!(env.run(&["cancel", &id1.to_string()]).status.success());
    let w2 = env.run(&["wait", &id2.to_string(), "--json", "--timeout", "10"]);
    assert!(w2.status.success());
    let j2: Value = serde_json::from_slice(&w2.stdout).unwrap();
    assert_eq!(j2["stdout_tail"].as_str().unwrap().trim(), "ALL_DEAD");
}

#[cfg(target_os = "macos")]
#[test]
fn cancel_stops_jobs_under_process_inspection_and_signal_sandboxes() {
    let probe = "(version 1)(allow default)(deny process-info*)";
    if !Command::new("sandbox-exec")
        .args(["-p", probe, "/usr/bin/true"])
        .status()
        .is_ok_and(|s| s.success())
    {
        return;
    }

    // Both full process-info denial and self-only visibility (`target others`) must fall back to
    // `-pgid` signalling for managed jobs and for foreground clients running in the same sandbox.
    for (tag, profile) in [
        ("sbx-deny", "(version 1)(allow default)(deny process-info*)"),
        (
            "sbx-self",
            "(version 1)(allow default)(deny process-info* (target others))",
        ),
    ] {
        let env = TestEnv::new(tag);
        let mut daemon_cmd = env.cmd_for("sandbox-exec");
        daemon_cmd
            .args(["-p", profile])
            .arg(&env.bin)
            .args(["-q", "--", "true"]);
        let start_out = daemon_cmd.output().unwrap();
        assert!(
            start_out.status.success(),
            "tag={tag}: sandboxed daemon start failed: stderr={}",
            String::from_utf8_lossy(&start_out.stderr)
        );

        // Managed job under sandboxed daemon.
        let pid_file = env.dir.join("managed.pid");
        let p_str = pid_file.display();
        let id1 = job_id(&env.run(&[
            "submit",
            "-c",
            "1",
            "--lock",
            "gpu0",
            "--json",
            "--shell",
            &format!(
                "echo $$ > \"{p_str}.tmp\" && mv \"{p_str}.tmp\" \"{p_str}\" && exec sleep 30"
            ),
        ]));
        wait_for_file(&pid_file, "sandboxed managed job never started");
        let child_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        assert!(env.run(&["cancel", &id1.to_string()]).status.success());
        let w1 = env.run(&["wait", &id1.to_string(), "--json", "--timeout", "10"]);
        let j1: Value = serde_json::from_slice(&w1.stdout).unwrap();
        assert_eq!(j1["job"]["state"], "cancelled", "tag={tag} job1={j1}");
        assert!(
            !is_pid_live(child_pid),
            "tag={tag}: sandboxed managed cancel left child pid {child_pid} alive"
        );

        // Foreground job where the client is also inside the same sandbox so neither daemon nor
        // client can call `proc_pidinfo` on the child.
        let fg_pid_file = env.dir.join("fg.pid");
        let fg_p_str = fg_pid_file.display();
        let mut fg_cmd = env.cmd_for("sandbox-exec");
        fg_cmd
            .args(["-p", profile])
            .arg(&env.bin)
            .args([
                "-q",
                "-c",
                "1",
                "--shell",
                &format!(
                    "echo $$ > \"{fg_p_str}.tmp\" && mv \"{fg_p_str}.tmp\" \"{fg_p_str}\" && exec sleep 30"
                ),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let fg_child = fg_cmd.spawn().unwrap();
        wait_for_file(&fg_pid_file, "sandboxed foreground job never started");
        let fg_pid: libc::pid_t = std::fs::read_to_string(&fg_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        let fg_id = st["running"][0]["id"].as_u64().unwrap();
        assert!(env.run(&["cancel", &fg_id.to_string()]).status.success());
        let fg_out = fg_child.wait_with_output().unwrap();
        assert!(
            !fg_out.status.success(),
            "tag={tag}: sandboxed foreground job exited cleanly after cancel"
        );
        assert!(
            !is_pid_live(fg_pid),
            "tag={tag}: sandboxed foreground cancel left child pid {fg_pid} alive"
        );
    }

    // A daemon denied `signal (target others)` can inspect processes but cannot kill foreign
    // foreground children; `RegisterPid` must reject the unsignallable PID so `ration cancel`
    // delegates teardown back to the connected unsandboxed client.
    let sig_profile = "(version 1)(allow default)(deny signal (target others))";
    if Command::new("sandbox-exec")
        .args(["-p", sig_profile, "/usr/bin/true"])
        .status()
        .is_ok_and(|s| s.success())
    {
        let env = TestEnv::new("sbx-sig");
        let mut daemon_cmd = env.cmd_for("sandbox-exec");
        daemon_cmd
            .args(["-p", sig_profile])
            .arg(&env.bin)
            .args(["-q", "--", "true"]);
        let start_out = daemon_cmd.output().unwrap();
        assert!(
            start_out.status.success(),
            "signal-sandboxed daemon start failed: stderr={}",
            String::from_utf8_lossy(&start_out.stderr)
        );

        let pid_file = env.dir.join("fg_sig.pid");
        let p_str = pid_file.display();
        let fg_child = env
            .cmd()
            .args([
                "-q",
                "-c",
                "1",
                "--shell",
                &format!(
                    "echo $$ > \"{p_str}.tmp\" && mv \"{p_str}.tmp\" \"{p_str}\" && exec sleep 30"
                ),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_file(&pid_file, "unsandboxed foreground job never started");
        let fg_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
        let fg_id = st["running"][0]["id"].as_u64().unwrap();
        assert!(env.run(&["cancel", &fg_id.to_string()]).status.success());
        let fg_out = fg_child.wait_with_output().unwrap();
        assert!(
            !fg_out.status.success(),
            "signal-sandboxed daemon cancel left foreground job running"
        );
        assert!(
            !is_pid_live(fg_pid),
            "signal-sandboxed daemon cancel left child pid {fg_pid} alive"
        );
    }
}

#[test]
fn submit_exclusive_enqueues_before_busy_sample_preserving_fifo() {
    let env = TestEnv::new("submit-ex-fifo");
    // Warm daemon so both submits hit an already-running daemon.
    assert!(env.run(&["-q", "-c", "1", "--", "true"]).status.success());

    // Launch `submit --exclusive` first, then a shared `submit -c 1` 30ms later (well inside the
    // 100ms busy-sampling window). The exclusive job must claim the lower job ID and run first.
    let ex_child = env
        .cmd()
        .args([
            "submit",
            "--exclusive",
            "--json",
            "--",
            "/bin/sleep",
            "0.25",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(30));
    let shared_out = env.run(&["submit", "-c", "1", "--json", "--", "true"]);
    let ex_out = ex_child.wait_with_output().unwrap();

    assert!(
        ex_out.status.success(),
        "exclusive submit failed: stderr={}",
        String::from_utf8_lossy(&ex_out.stderr)
    );
    assert!(
        shared_out.status.success(),
        "shared submit failed: stderr={}",
        String::from_utf8_lossy(&shared_out.stderr)
    );
    let ex_json: Value = serde_json::from_slice(&ex_out.stdout).unwrap();
    let shared_json: Value = serde_json::from_slice(&shared_out.stdout).unwrap();
    let ex_id = ex_json["job_id"].as_u64().unwrap();
    let shared_id = shared_json["job_id"].as_u64().unwrap();
    assert!(
        ex_id < shared_id,
        "shared submit jumped ahead of earlier exclusive submit: ex={ex_json} shared={shared_json}"
    );
    assert_eq!(ex_json["state"].as_str(), Some("running"));
    assert_eq!(shared_json["state"].as_str(), Some("queued"));

    assert!(
        env.run(&["wait", &shared_id.to_string(), "-t", "10"])
            .status
            .success()
    );
}
