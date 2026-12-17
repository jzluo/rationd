use super::*;

#[test]
fn exclusive_drains_shared_and_blocks_later_shared() {
    let env = TestEnv::new("exclusive");
    let log_file = env.dir.join("timeline.log");
    let log_str = log_file.display().to_string();

    // Job 1 (shared, 2/4 CPUs): runs for 0.6s.
    let mut j1 = env
        .cmd()
        .args([
            "-c",
            "2",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            &format!("echo s1_start >> '{log_str}'; sleep 0.6; echo s1_end >> '{log_str}'"),
        ])
        .spawn()
        .unwrap();

    // Wait until s1 actually started.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&log_file)
        .unwrap_or_default()
        .contains("s1_start")
    {
        assert!(Instant::now() < deadline, "s1 did not start in time");
        thread::sleep(Duration::from_millis(20));
    }

    // Job 2 (exclusive): must wait for s1_end before starting.
    let mut j2 = env
        .cmd()
        .args([
            "--exclusive",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            &format!("echo ex_start >> '{log_str}'; sleep 0.4; echo ex_end >> '{log_str}'"),
        ])
        .spawn()
        .unwrap();

    thread::sleep(Duration::from_millis(120));

    // Job 3 (shared, 2/4 CPUs): even though 2/4 CPUs are unused while s1 runs,
    // it must not jump ahead of the waiting exclusive job.
    let mut j3 = env
        .cmd()
        .args([
            "-c",
            "2",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            &format!("echo s2_start >> '{log_str}'; echo s2_end >> '{log_str}'"),
        ])
        .spawn()
        .unwrap();

    assert!(j1.wait().unwrap().success());
    assert!(j2.wait().unwrap().success());
    assert!(j3.wait().unwrap().success());

    let lines: Vec<String> = std::fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            "s1_start", "s1_end", "ex_start", "ex_end", "s2_start", "s2_end"
        ]
    );
}

#[test]
fn dependencies_after_and_after_any_end_to_end() {
    let env = TestEnv::new("deps");

    // Pause dispatch while queuing the chain so id1 cannot finish before dependents are submitted.
    assert!(env.run(&["pause"]).status.success());

    // 1. Failing parent job.
    let id1 = job_id(&env.run(&["submit", "-c", "2", "--json", "--shell", "exit 7"]));

    // 2. Dependent with --after must cancel when id1 fails.
    let id2 = job_id(&env.run(&[
        "submit",
        "-c",
        "2",
        "--after",
        &id1.to_string(),
        "--json",
        "--shell",
        "echo should_not_run",
    ]));

    // 3. Dependent with --after-any must run even though id1 failed.
    let id3 = job_id(&env.run(&[
        "submit",
        "-c",
        "2",
        "--after-any",
        &id1.to_string(),
        "--json",
        "--shell",
        "echo cleanup_ran",
    ]));

    assert!(env.run(&["resume"]).status.success());

    let w2 = env
        .cmd()
        .args(["wait", &id2.to_string(), "--json", "--timeout", "10"])
        .output()
        .unwrap();
    let j2: Value = serde_json::from_slice(&w2.stdout).unwrap();
    assert_eq!(j2["job"]["state"], "cancelled");
    assert_eq!(
        j2["job"]["cancel_reason"],
        format!("dependency #{id1} failed")
    );

    let w2_text = env.run(&["wait", &id2.to_string(), "--timeout", "10"]);
    assert_eq!(w2_text.status.code(), Some(130));
    assert!(
        String::from_utf8_lossy(&w2_text.stderr).contains(&format!(
            "[ration] job #{id2} cancelled: dependency #{id1} failed"
        )),
        "stderr={}",
        String::from_utf8_lossy(&w2_text.stderr)
    );

    let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    let recent_j2 = st["recent"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == id2)
        .unwrap();
    assert_eq!(
        recent_j2["cancel_reason"],
        format!("dependency #{id1} failed")
    );

    let w3 = env
        .cmd()
        .args(["wait", &id3.to_string(), "--json", "--timeout", "10"])
        .output()
        .unwrap();
    let j3: Value = serde_json::from_slice(&w3.stdout).unwrap();
    assert_eq!(j3["job"]["state"], "completed");
    assert!(j3["stdout_tail"].as_str().unwrap().contains("cleanup_ran"));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_cpu_pool_pins_disjoint_slices_at_kernel_level() {
    use std::os::unix::process::CommandExt;

    let env = TestEnv::new("linux-pin");

    let cfg_out = env.run(&["config"]);
    assert!(cfg_out.status.success());
    let cfg_json: Value = serde_json::from_slice(&cfg_out.stdout).unwrap();
    let allowed_spec = cfg_json["hardware"]["allowed_cpus_list"]
        .as_str()
        .unwrap_or("");
    let mut allowed = Vec::new();
    for part in allowed_spec
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some((a, b)) = part.split_once('-')
            && let (Ok(s), Ok(e)) = (a.parse::<u32>(), b.parse::<u32>())
        {
            allowed.extend(s..=e);
        } else if let Ok(id) = part.parse::<u32>() {
            allowed.push(id);
        }
    }
    if allowed.len() < 2 {
        return;
    }

    // When >= 3 CPUs are available (including 4-core GitHub Actions runners), exclude `allowed[0]`
    // via sched_setaffinity while still listing it in RATION_CPU_POOL so we also verify
    // non-zero-based OS affinity masks and cpu_pool intersection against OS affinity.
    let (pool_ids, raw_pool_spec, restrict_affinity) = if allowed.len() >= 3 {
        let slice = &allowed[1..3];
        (
            slice.to_vec(),
            format!("{},{},{}", allowed[0], slice[0], slice[1]),
            true,
        )
    } else {
        let slice = &allowed[..2];
        (slice.to_vec(), format!("{},{}", slice[0], slice[1]), false)
    };

    let make_cmd = |extra: &[&str]| {
        let mut c = env.cmd();
        c.env("RATION_CPU_POOL", &raw_pool_spec)
            .env("RATION_MAX_CPUS", "2")
            .args(extra);
        if restrict_affinity {
            let mask_cpus = pool_ids.clone();
            unsafe {
                c.pre_exec(move || {
                    let mut set: libc::cpu_set_t = std::mem::zeroed();
                    libc::CPU_ZERO(&mut set);
                    for &cpu in &mask_cpus {
                        let idx = cpu as usize;
                        if idx < std::mem::size_of::<libc::cpu_set_t>() * 8 {
                            libc::CPU_SET(idx, &mut set);
                        }
                    }
                    if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        c
    };

    // Autostart the daemon under the restricted affinity mask before launching concurrent jobs.
    assert!(
        make_cmd(&["-c", "1", "-q", "--", "true"])
            .status()
            .unwrap()
            .success()
    );

    // Two concurrent 1-core shared jobs must get disjoint 1-core slices from `pool_ids`
    // and `nproc` inside each must report 1 (proving real sched_setaffinity enforcement).
    let j1 = make_cmd(&[
        "-c",
        "1",
        "-q",
        "--",
        "/bin/sh",
        "-c",
        "echo NPROC=$(nproc) LIST=$RATION_CPU_LIST; sleep 0.4",
    ])
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();

    thread::sleep(Duration::from_millis(80));

    let j2 = make_cmd(&[
        "-c",
        "1",
        "-q",
        "--",
        "/bin/sh",
        "-c",
        "echo NPROC=$(nproc) LIST=$RATION_CPU_LIST; sleep 0.4",
    ])
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();

    let o1 = String::from_utf8_lossy(&j1.wait_with_output().unwrap().stdout)
        .trim()
        .to_string();
    let o2 = String::from_utf8_lossy(&j2.wait_with_output().unwrap().stdout)
        .trim()
        .to_string();

    assert!(o1.starts_with("NPROC=1 "), "o1={o1}");
    assert!(o2.starts_with("NPROC=1 "), "o2={o2}");
    let parse_list = |out: &str| -> std::collections::BTreeSet<u32> {
        let spec = out
            .split("LIST=")
            .nth(1)
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("");
        let mut set = std::collections::BTreeSet::new();
        for part in spec.split(',').filter(|s| !s.is_empty()) {
            if let Some((a, b)) = part.split_once('-') {
                set.extend(a.parse::<u32>().unwrap()..=b.parse::<u32>().unwrap());
            } else {
                set.insert(part.parse::<u32>().unwrap());
            }
        }
        set
    };
    let expected_all: std::collections::BTreeSet<u32> = pool_ids.iter().copied().collect();
    let s1 = parse_list(&o1);
    let s2 = parse_list(&o2);
    assert_eq!(s1.len(), 1, "o1={o1}");
    assert_eq!(s2.len(), 1, "o2={o2}");
    assert!(
        s1.is_disjoint(&s2),
        "concurrent jobs must receive disjoint CPU slices: {o1} vs {o2}"
    );
    let union: std::collections::BTreeSet<u32> = s1.union(&s2).copied().collect();
    assert_eq!(union, expected_all, "o1={o1} o2={o2}");

    // Exclusive inside explicit pool gets both CPUs of the pool.
    let ex = make_cmd(&[
        "--exclusive",
        "-q",
        "--",
        "/bin/sh",
        "-c",
        "echo NPROC=$(nproc) LIST=$RATION_CPU_LIST",
    ])
    .output()
    .unwrap();
    assert!(ex.status.success());
    let ex_out = String::from_utf8_lossy(&ex.stdout).trim().to_string();
    assert!(ex_out.starts_with("NPROC=2 "), "ex_out={ex_out}");
    assert_eq!(parse_list(&ex_out), expected_all, "ex_out={ex_out}");
}

#[test]
fn max_wait_exits_124_without_running_when_queued_behind_exclusive() {
    let env = TestEnv::new("max-wait");
    let marker = env.dir.join("should-not-run");

    let blocker = job_id(&env.run(&[
        "submit",
        "--exclusive",
        "--label",
        "long-bench",
        "--json",
        "--",
        "/bin/sleep",
        "5",
    ]));

    let out = env.run(&[
        "--max-wait",
        "1",
        "--",
        "/bin/sh",
        "-c",
        &format!("touch '{}'", marker.display()),
    ]);
    assert_eq!(out.status.code(), Some(124));
    assert!(!marker.exists(), "timed-out queued command must not run");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("gave up after 1s in the queue") && err.contains("long-bench"),
        "stderr: {err}"
    );

    let _ = env.run(&["cancel", &blocker.to_string()]);
}

#[test]
fn foreground_after_runs_binary_created_by_dependency() {
    let env = TestEnv::new("after-bin");
    let exec_dir = ExecDir::new("after-bin");
    let generated = exec_dir.0.join("built_tool");

    let build_id = job_id(&env.run(&[
        "submit",
        "-c",
        "1",
        "--json",
        "--shell",
        &format!(
            "sleep 0.2; printf '#!/bin/sh\\necho built_ok\\n' > '{0}'; chmod +x '{0}'",
            generated.display()
        ),
    ]));

    let run = env.run(&[
        "-q",
        "--after",
        &build_id.to_string(),
        "--",
        generated.to_str().unwrap(),
    ]);
    assert!(
        run.status.success(),
        "code={:?} stderr={}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "built_ok");
}

#[test]
fn time_limit_cancels_running_jobs_and_excludes_queue_time() {
    let env = TestEnv::new("time-limit");

    // 1. Submitted job exceeding --time-limit is cancelled with a reason.
    let sub_id = job_id(&env.run(&[
        "submit",
        "-c",
        "1",
        "--time-limit",
        "1",
        "--json",
        "--",
        "/bin/sleep",
        "30",
    ]));
    let w = env.run(&["wait", &sub_id.to_string(), "--timeout", "10"]);
    assert_eq!(w.status.code(), Some(130));
    assert!(
        String::from_utf8_lossy(&w.stderr).contains(&format!(
            "[ration] job #{sub_id} cancelled: exceeded time limit of 1s"
        )),
        "stderr={}",
        String::from_utf8_lossy(&w.stderr)
    );

    // 2. Foreground job exceeding --time-limit prints the cancel reason on stderr.
    let fg = env.run(&["-c", "1", "--time-limit", "1", "--", "/bin/sleep", "30"]);
    assert!(!fg.status.success());
    assert!(
        String::from_utf8_lossy(&fg.stderr).contains("cancelled: exceeded time limit of 1s"),
        "stderr={}",
        String::from_utf8_lossy(&fg.stderr)
    );

    // 2b. Cancelled foreground job that traps TERM and exits 0 returns 130; non-zero exit stays as-is.
    let trap_zero = env.run(&[
        "-c",
        "1",
        "--time-limit",
        "1",
        "--shell",
        "trap 'exit 0' TERM; sleep 5 & wait",
    ]);
    assert_eq!(trap_zero.status.code(), Some(130));
    assert!(
        String::from_utf8_lossy(&trap_zero.stderr).contains("cancelled: exceeded time limit of 1s"),
        "stderr={}",
        String::from_utf8_lossy(&trap_zero.stderr)
    );

    let trap_nonzero = env.run(&[
        "-c",
        "1",
        "--time-limit",
        "1",
        "--shell",
        "trap 'exit 42' TERM; sleep 5 & wait",
    ]);
    assert_eq!(trap_nonzero.status.code(), Some(42));
    assert!(
        String::from_utf8_lossy(&trap_nonzero.stderr)
            .contains("cancelled: exceeded time limit of 1s"),
        "stderr={}",
        String::from_utf8_lossy(&trap_nonzero.stderr)
    );

    // 3. Queue time does not count against --time-limit.
    let blocker = job_id(&env.run(&["submit", "-c", "4", "--json", "--", "/bin/sleep", "1.5"]));
    let queued = job_id(&env.run(&[
        "submit",
        "-c",
        "1",
        "--time-limit",
        "1",
        "--json",
        "--",
        "/bin/echo",
        "after_queue",
    ]));
    assert!(
        env.run(&["wait", &blocker.to_string(), "--timeout", "10"])
            .status
            .success()
    );
    assert_eq!(env.wait_stdout(queued).trim(), "after_queue");
}

#[test]
fn sticky_budget_persists_offline_and_across_idle_exit() {
    let env = TestEnv::new("budget-sticky");
    let cfg_path = env.dir.join("config.json");
    let run_no_env_budget = |args: &[&str]| {
        env.cmd()
            .env_remove("RATION_MAX_CPUS")
            .env_remove("RATION_MAX_MEM")
            .env("RATION_IDLE_SECS", "1")
            .args(args)
            .output()
            .unwrap()
    };

    // Read-only `ration budget` does not start a daemon or create config.json.
    let query = run_no_env_budget(&["budget"]);
    assert!(query.status.success());
    assert!(!env.sock.exists(), "read-only budget started daemon");
    assert!(!cfg_path.exists(), "read-only budget created config.json");

    // Seed config.json with unrelated keys to verify they are preserved.
    std::fs::write(
        &cfg_path,
        r#"{"hosts":{"devbox":{"ssh_target":"devbox"}},"idle_secs":1}"#,
    )
    .unwrap();

    // Offline budget update saves to config.json without starting a daemon.
    let offline = run_no_env_budget(&["budget", "-c", "2", "-m", "1G"]);
    assert!(
        offline.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&offline.stderr)
    );
    assert!(!env.sock.exists(), "offline budget update started daemon");
    let saved: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    assert_eq!(saved["max_cpus"], 2);
    assert_eq!(saved["max_mem"], "1G");
    assert_eq!(saved["hosts"]["devbox"]["ssh_target"], "devbox");

    // First job starts the daemon with the saved budget from config.json.
    assert!(run_no_env_budget(&["-q", "--", "true"]).status.success());
    let st1: Value =
        serde_json::from_slice(&run_no_env_budget(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st1["max_cpus"], 2);
    assert_eq!(st1["max_mem_mb"], 1024);

    // Live budget change updates both the running daemon and config.json, and still allows idle-exit.
    let live = run_no_env_budget(&["budget", "-c", "1", "-m", "2G"]);
    assert!(
        live.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&live.stderr)
    );
    let st2: Value =
        serde_json::from_slice(&run_no_env_budget(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st2["max_cpus"], 1);
    assert_eq!(st2["max_mem_mb"], 2048);

    let deadline = Instant::now() + Duration::from_secs(6);
    while env.sock.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon did not idle-exit after saving sticky budget"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // Starting a new daemon picks up the persisted budget.
    assert!(run_no_env_budget(&["-q", "--", "true"]).status.success());
    let st3: Value =
        serde_json::from_slice(&run_no_env_budget(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st3["max_cpus"], 1);
    assert_eq!(st3["max_mem_mb"], 2048);

    // `--reset` rejects conflicting flags, clears saved keys, and restores host defaults across restarts.
    assert_eq!(
        run_no_env_budget(&["budget", "--reset", "-c", "2"])
            .status
            .code(),
        Some(2)
    );
    let rst = run_no_env_budget(&["budget", "--reset"]);
    assert!(
        rst.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&rst.stderr)
    );
    let host_cpus = st3["hardware"]["total_cpus"].as_u64().unwrap();
    let host_mem = st3["hardware"]["total_mem_mb"].clone();
    let st4: Value =
        serde_json::from_slice(&run_no_env_budget(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st4["max_cpus"].as_u64(), Some(host_cpus));
    assert_eq!(st4["max_mem_mb"], host_mem);
    let after_reset: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    assert!(after_reset.get("max_cpus").is_none() && after_reset.get("max_mem").is_none());
    assert_eq!(after_reset["hosts"]["devbox"]["ssh_target"], "devbox");
    assert!(run_no_env_budget(&["daemon", "stop"]).status.success());
    assert!(run_no_env_budget(&["-q", "--", "true"]).status.success());
    let st5: Value =
        serde_json::from_slice(&run_no_env_budget(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st5["max_cpus"].as_u64(), Some(host_cpus));
    assert_eq!(st5["max_mem_mb"], host_mem);
}

#[test]
fn default_cpu_reservation_zero_opt_out_and_default_cpus_clamping() {
    let env = TestEnv::new("unsized-caps");

    // When unset, `ration config` omits `default_cpus`.
    let cfg_out = env.run(&["config"]);
    assert!(cfg_out.status.success());
    let cfg: Value = serde_json::from_slice(&cfg_out.stdout).unwrap();
    assert!(
        cfg.get("default_cpus").is_none(),
        "expected default_cpus omitted: {cfg}"
    );
    let host_total = cfg["hardware"]["total_cpus"].as_u64().unwrap();

    let probe = "echo MODE=$RATION_MODE CPUS=$RATION_CPUS CARGO=${CARGO_BUILD_JOBS:-unset} RUST_TEST=${RUST_TEST_THREADS:-unset} NEXTEST=${NEXTEST_TEST_THREADS:-unset} GO=${GOMAXPROCS:-unset} CMAKE=${CMAKE_BUILD_PARALLEL_LEVEL:-unset} RAYON=${RAYON_NUM_THREADS:-unset} OMP=${OMP_NUM_THREADS:-unset} TOKIO=${TOKIO_WORKER_THREADS:-unset}";

    // 1. Default full-host budget (no RATION_MAX_CPUS): omitting `-c` reserves host_total and
    //    leaves thread-count variables unset so native tools keep their own defaults.
    let full_env = TestEnv::new("full-def");
    let mut full_cmd = full_env.cmd();
    full_cmd.env_remove("RATION_MAX_CPUS");
    for var in ["RAYON_NUM_THREADS", "TOKIO_WORKER_THREADS"] {
        full_cmd.env_remove(var);
    }
    let full_out = full_cmd
        .args(["-q", "--", "/bin/sh", "-c", probe])
        .output()
        .unwrap();
    assert!(
        full_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&full_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&full_out.stdout).trim(),
        format!(
            "MODE=shared CPUS={host_total} CARGO=unset RUST_TEST=unset NEXTEST=unset GO=unset CMAKE=unset RAYON=unset OMP=unset TOKIO=unset"
        )
    );

    // 2. Lowered budget (TestEnv sets RATION_MAX_CPUS=4): omitting `-c` reserves 4 and sets
    //    thread-count variables when 4 < host_total.
    let mut lowered_cmd = env.cmd();
    for var in ["RAYON_NUM_THREADS", "TOKIO_WORKER_THREADS"] {
        lowered_cmd.env_remove(var);
    }
    let lowered_out = lowered_cmd
        .args(["-q", "--", "/bin/sh", "-c", probe])
        .output()
        .unwrap();
    assert!(lowered_out.status.success());
    let expected_lowered = if host_total > 4 {
        "MODE=shared CPUS=4 CARGO=4 RUST_TEST=4 NEXTEST=4 GO=4 CMAKE=4 RAYON=4 OMP=4 TOKIO=4"
    } else {
        "MODE=shared CPUS=4 CARGO=unset RUST_TEST=unset NEXTEST=unset GO=unset CMAKE=unset RAYON=unset OMP=unset TOKIO=unset"
    };
    assert_eq!(
        String::from_utf8_lossy(&lowered_out.stdout).trim(),
        expected_lowered
    );

    // 3. Explicit `-c 0` opts out of CPU reservation and omits thread-count variables even under a lowered budget.
    let mut zero_cmd = env.cmd();
    for var in ["RAYON_NUM_THREADS", "TOKIO_WORKER_THREADS"] {
        zero_cmd.env_remove(var);
    }
    let zero_out = zero_cmd
        .args(["-c", "0", "-q", "--", "/bin/sh", "-c", probe])
        .output()
        .unwrap();
    assert!(zero_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&zero_out.stdout).trim(),
        format!(
            "MODE=shared CPUS={host_total} CARGO=unset RUST_TEST=unset NEXTEST=unset GO=unset CMAKE=unset RAYON=unset OMP=unset TOKIO=unset"
        )
    );

    // `--exclusive -c 0` is rejected with exit 2.
    let bad_ex = env.run(&["--exclusive", "-c", "0", "--", "true"]);
    assert_eq!(bad_ex.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad_ex.stderr)
            .contains("--cpus 0 cannot be combined with --exclusive"),
        "stderr={}",
        String::from_utf8_lossy(&bad_ex.stderr)
    );

    // 4. Setting RATION_DEFAULT_CPUS=2 with startup budget 1 clamps dynamically: starts at 1,
    //    then rises to 2 after `ration budget -c 2` without restarting the daemon.
    if host_total >= 2 {
        let dyn_env = TestEnv::new("def-dyn");
        let mut dyn_cmd1 = dyn_env.cmd();
        dyn_cmd1
            .env("RATION_MAX_CPUS", "1")
            .env("RATION_DEFAULT_CPUS", "2");
        for var in ["RAYON_NUM_THREADS", "TOKIO_WORKER_THREADS"] {
            dyn_cmd1.env_remove(var);
        }
        let dyn_out1 = dyn_cmd1
            .args(["-q", "--", "/bin/sh", "-c", probe])
            .output()
            .unwrap();
        assert!(dyn_out1.status.success());
        assert_eq!(
            String::from_utf8_lossy(&dyn_out1.stdout).trim(),
            "MODE=shared CPUS=1 CARGO=1 RUST_TEST=1 NEXTEST=1 GO=1 CMAKE=1 RAYON=1 OMP=1 TOKIO=1"
        );

        let budget_out = dyn_env
            .cmd()
            .env("RATION_MAX_CPUS", "1")
            .env("RATION_DEFAULT_CPUS", "2")
            .args(["budget", "-c", "2"])
            .output()
            .unwrap();
        assert!(
            budget_out.status.success(),
            "budget -c 2 failed: {}",
            String::from_utf8_lossy(&budget_out.stderr)
        );
        let mut dyn_cmd2 = dyn_env.cmd();
        dyn_cmd2
            .env("RATION_MAX_CPUS", "1")
            .env("RATION_DEFAULT_CPUS", "2");
        for var in ["RAYON_NUM_THREADS", "TOKIO_WORKER_THREADS"] {
            dyn_cmd2.env_remove(var);
        }
        let dyn_out2 = dyn_cmd2
            .args(["-q", "--", "/bin/sh", "-c", probe])
            .output()
            .unwrap();
        assert!(dyn_out2.status.success());
        assert_eq!(
            String::from_utf8_lossy(&dyn_out2.stdout).trim(),
            "MODE=shared CPUS=2 CARGO=2 RUST_TEST=2 NEXTEST=2 GO=2 CMAKE=2 RAYON=2 OMP=2 TOKIO=2"
        );
    }
}

#[test]
fn unsized_jobs_run_concurrently_past_full_cpu_budget_and_barrier() {
    let env = TestEnv::new("unsized-budget");
    let s1_started = env.dir.join("s1.started");
    let s1_gate = env.dir.join("s1.gate");
    let def_started = env.dir.join("def.started");
    let u1_started = env.dir.join("u1.started");
    let u2_started = env.dir.join("u2.started");
    let u_gate = env.dir.join("u.gate");

    // Job #1 omits `-c`: by default it reserves the full 4-CPU budget.
    let s1 = job_id(&env.run(&[
        "submit",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done",
            s1_started.display(),
            s1_gate.display()
        ),
    ]));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !s1_started.exists() {
        assert!(Instant::now() < deadline, "s1 did not start");
        thread::sleep(Duration::from_millis(20));
    }

    // A second default job (omitting `-c`) queues behind #1 and sets the CPU barrier.
    let def2 = job_id(&env.run(&[
        "submit",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &format!("touch '{}'; echo def2_done", def_started.display()),
    ]));

    // Two explicit `-c 0` jobs submitted behind #2 must both start immediately and run concurrently.
    let u1 = job_id(&env.run(&[
        "submit",
        "-c",
        "0",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done",
            u1_started.display(),
            u_gate.display()
        ),
    ]));
    let u2 = job_id(&env.run(&[
        "submit",
        "-c",
        "0",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done",
            u2_started.display(),
            u_gate.display()
        ),
    ]));

    let deadline = Instant::now() + Duration::from_secs(5);
    while !u1_started.exists() || !u2_started.exists() {
        assert!(
            Instant::now() < deadline,
            "explicit `-c 0` jobs did not bypass full CPU budget and CPU barrier"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !def_started.exists(),
        "default job without `-c` must queue behind full budget"
    );

    let snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(snap["used_cpus"], 4);
    assert_eq!(snap["running"].as_array().unwrap().len(), 3);
    assert_eq!(snap["queued"].as_array().unwrap().len(), 1);
    assert_eq!(snap["queued"][0]["id"], def2);
    assert_eq!(snap["queued"][0]["effective_cpus"], 4);

    // Status text shows `-` (not `0`) for `-c 0` jobs, `4` for default jobs, and `+2 unrationed` in header.
    let status_txt = String::from_utf8_lossy(&env.run(&["status"]).stdout).into_owned();
    assert!(
        status_txt.contains("(+2 unrationed)"),
        "status:\n{status_txt}"
    );
    assert!(status_txt.contains("  -  "), "status:\n{status_txt}");
    assert!(status_txt.contains("  4  "), "status:\n{status_txt}");

    std::fs::write(&u_gate, "").unwrap();
    std::fs::write(&s1_gate, "").unwrap();
    for id in [u1, u2, s1, def2] {
        let w = env.run(&["wait", &id.to_string(), "--timeout", "10"]);
        assert!(w.status.success(), "job #{id} failed");
    }
}

#[test]
fn exclusive_drains_running_unsized_job_and_blocks_later_unsized() {
    let env = TestEnv::new("unsized-excl");
    let log_file = env.dir.join("timeline.log");
    let u1_started = env.dir.join("u1.started");
    let u1_gate = env.dir.join("u1.gate");
    let ex_started = env.dir.join("ex.started");
    let ex_gate = env.dir.join("ex.gate");

    let u1 = job_id(&env.run(&[
        "submit",
        "-c",
        "0",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "echo u1_start >> '{}'; touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done; echo u1_end >> '{}'",
            log_file.display(),
            u1_started.display(),
            u1_gate.display(),
            log_file.display()
        ),
    ]));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !u1_started.exists() {
        assert!(Instant::now() < deadline, "u1 did not start");
        thread::sleep(Duration::from_millis(20));
    }

    // Exclusive job must wait for the running unsized job.
    let ex = job_id(&env.run(&[
        "submit",
        "--exclusive",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "echo ex_start >> '{}'; touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done; echo ex_end >> '{}'",
            log_file.display(),
            ex_started.display(),
            ex_gate.display(),
            log_file.display()
        ),
    ]));

    // Unrationed (`-c 0`) job submitted behind the queued exclusive job must wait for it.
    let u2 = job_id(&env.run(&[
        "submit",
        "-c",
        "0",
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &format!(
            "echo u2_start >> '{}'; echo u2_end >> '{}'",
            log_file.display(),
            log_file.display()
        ),
    ]));

    let snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(snap["running"].as_array().unwrap().len(), 1);
    assert_eq!(snap["running"][0]["id"], u1);
    assert_eq!(snap["queued"].as_array().unwrap().len(), 2);
    assert_eq!(snap["queued"][0]["id"], ex);
    assert_eq!(snap["queued"][1]["id"], u2);

    // Release u1 -> ex starts, u2 stays queued while ex runs.
    std::fs::write(&u1_gate, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ex_started.exists() {
        assert!(
            Instant::now() < deadline,
            "ex did not start after u1 finished"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let snap_ex: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(snap_ex["exclusive_active"], ex);
    assert_eq!(snap_ex["queued"].as_array().unwrap().len(), 1);
    assert_eq!(snap_ex["queued"][0]["id"], u2);

    // Release ex -> u2 completes after ex.
    std::fs::write(&ex_gate, "").unwrap();
    for id in [u1, ex, u2] {
        let w = env.run(&["wait", &id.to_string(), "--timeout", "10"]);
        assert!(w.status.success(), "job #{id} failed");
    }

    let lines: Vec<String> = std::fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            "u1_start", "u1_end", "ex_start", "ex_end", "u2_start", "u2_end"
        ]
    );
}

#[test]
fn default_budget_uses_all_resources_and_exclusive_respects_budget() {
    let env = TestEnv::new("default-all-budget");
    let missing_cfg = env.dir.join("no-config.json");

    let mut cfg_cmd = env.cmd();
    cfg_cmd
        .env("RATION_CONFIG", &missing_cfg)
        .env_remove("RATION_MAX_CPUS")
        .env_remove("RATION_MAX_MEM")
        .env_remove("RATION_CPU_POOL");
    let cfg_out = cfg_cmd.arg("config").output().unwrap();
    assert!(cfg_out.status.success());
    let cfg: Value = serde_json::from_slice(&cfg_out.stdout).unwrap();
    let host_cpus = cfg["hardware"]["total_cpus"].as_u64().unwrap();
    let host_mem = cfg["hardware"]["total_mem_mb"].clone();
    assert_eq!(cfg["max_cpus"].as_u64(), Some(host_cpus));
    assert!(
        cfg.get("max_mem").is_some() == !host_mem.is_null(),
        "cfg={cfg}"
    );

    // Start the daemon with default (full-host) budget and verify `--exclusive` gets all CPUs
    // without injecting thread caps.
    let probe = "echo MODE=$RATION_MODE CPUS=$RATION_CPUS CARGO=${CARGO_BUILD_JOBS:-unset} OMP=${OMP_NUM_THREADS:-unset}";
    let mut full_cmd = env.cmd();
    full_cmd
        .env("RATION_CONFIG", &missing_cfg)
        .env_remove("RATION_MAX_CPUS")
        .env_remove("RATION_MAX_MEM")
        .env_remove("RATION_CPU_POOL")
        .env_remove("CARGO_BUILD_JOBS")
        .env_remove("OMP_NUM_THREADS");
    let full_out = full_cmd
        .args(["--exclusive", "-q", "--", "/bin/sh", "-c", probe])
        .output()
        .unwrap();
    assert!(
        full_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&full_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&full_out.stdout).trim(),
        format!("MODE=exclusive CPUS={host_cpus} CARGO=unset OMP=unset")
    );
    let st0: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st0["max_cpus"].as_u64(), Some(host_cpus));
    assert_eq!(st0["max_mem_mb"], host_mem);

    // Lower live budget to 1 CPU and 1 GiB memory: `--exclusive` respects both ceilings.
    let lowered = env.run(&["budget", "-c", "1", "--mem", "1G"]);
    assert!(
        lowered.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&lowered.stderr)
    );

    let mut cap_cmd = env.cmd();
    cap_cmd
        .env_remove("CARGO_BUILD_JOBS")
        .env_remove("OMP_NUM_THREADS");
    let cap_out = cap_cmd
        .args(["--exclusive", "-q", "--", "/bin/sh", "-c", probe])
        .output()
        .unwrap();
    assert!(
        cap_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&cap_out.stderr)
    );
    let expected_cap = if host_cpus > 1 { "1" } else { "unset" };
    assert_eq!(
        String::from_utf8_lossy(&cap_out.stdout).trim(),
        format!("MODE=exclusive CPUS=1 CARGO={expected_cap} OMP={expected_cap}")
    );

    let over_mem = env.run(&["--exclusive", "--mem", "2G", "--", "true"]);
    assert!(!over_mem.status.success());
    let over_err = String::from_utf8_lossy(&over_mem.stderr);
    assert!(
        over_err.contains("exceeds host max_mem"),
        "stderr={over_err}"
    );

    // `budget --reset` restores the startup full-host budget.
    let reset = env.run(&["budget", "--reset"]);
    assert!(reset.status.success());
    let st: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(st["max_cpus"].as_u64(), Some(host_cpus));
    assert_eq!(st["max_mem_mb"], host_mem);
}
