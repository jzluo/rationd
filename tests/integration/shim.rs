use super::*;

#[test]
fn cargo_shim_routes_build_bench_passthrough_and_nested() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let env = TestEnv::new("shim");
    let exec_dir = ExecDir::new("shim-exec");
    let shim_dir = exec_dir.0.join("shim-bin");
    let real_dir = exec_dir.0.join("real-bin");
    std::fs::create_dir_all(&shim_dir).unwrap();
    std::fs::create_dir_all(&real_dir).unwrap();

    // Symlink `cargo` -> ration binary.
    let shim_cargo = shim_dir.join("cargo");
    symlink(&env.bin, &shim_cargo).unwrap();

    // Create a mock real `cargo` that prints its env and args.
    let real_cargo = real_dir.join("cargo");
    std::fs::write(
        &real_cargo,
        "#!/bin/sh\necho \"HELD=${RATION_HELD:-0} MODE=${RATION_MODE:-none} JOBS=${CARGO_BUILD_JOBS:-none} ARGS=$*\"\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&real_cargo).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&real_cargo, perms).unwrap();

    let combined_path = format!(
        "{}:{}:/usr/bin:/bin",
        shim_dir.display(),
        real_dir.display()
    );

    let run_shim = |args: &[&str], extra_env: &[(&str, &str)]| -> String {
        let mut c = Command::new(&shim_cargo);
        c.args(args)
            .env("PATH", &combined_path)
            .env("RATION_STATE_DIR", &env.dir)
            .env("RATION_SOCKET", &env.sock)
            .env("RATION_CONFIG", env.dir.join("config.json"))
            .env("RATION_MAX_CPUS", "4")
            .env_remove("RATION_DEFAULT_CPUS")
            .env("RATION_SHARED_QOS", "none")
            .env_remove("RATION_CPU_POOL")
            .env_remove("RATION_CPU_LIST")
            .env_remove("RATION_HELD")
            .env_remove("RATION_JOB_ID")
            .env_remove("RATION_MAX_WAIT")
            .env_remove("RATION_BYPASS")
            .env_remove("RATION_SHIM_PID")
            .env_remove("RATION_SHIM_DEPTH")
            .env_remove("CARGO_BUILD_JOBS")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("NEXTEST_TEST_THREADS")
            .env_remove("GOMAXPROCS")
            .env_remove("CMAKE_BUILD_PARALLEL_LEVEL")
            .env_remove("OMP_NUM_THREADS")
            .env_remove("BASH_ENV")
            .env_remove("SSH_CLIENT")
            .env_remove("SSH2_CLIENT");
        for (k, v) in extra_env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // 1. Fast metadata command passes straight through.
    assert_eq!(
        run_shim(&["--version"], &[]),
        "HELD=0 MODE=none JOBS=none ARGS=--version"
    );

    let cfg: Value = serde_json::from_slice(&env.run(&["config"]).stdout).unwrap();
    let host_total = cfg["hardware"]["total_cpus"].as_u64().unwrap();
    let expected_budget_jobs = if host_total > 4 { "4" } else { "none" };

    // 2. `cargo build` without `-j` reserves the active CPU budget (4) and caps thread vars when below host total.
    assert_eq!(
        run_shim(&["build", "--release"], &[]),
        format!("HELD=1 MODE=shared JOBS={expected_budget_jobs} ARGS=build --release")
    );

    // 3. `cargo test -j 3` respects explicit `-j 3`.
    assert_eq!(
        run_shim(&["test", "-j", "3"], &[]),
        "HELD=1 MODE=shared JOBS=3 ARGS=test -j 3"
    );

    // 4. `cargo bench` acquires an exclusive slot using the active CPU budget.
    assert_eq!(
        run_shim(&["bench"], &[]),
        format!("HELD=1 MODE=exclusive JOBS={expected_budget_jobs} ARGS=bench")
    );

    // 5. Nested invocation (`RATION_HELD=1`) bypasses cleanly without deadlocking,
    //    and exclusive cargo subcommands warn inside a live job.
    assert_eq!(
        run_shim(&["build"], &[("RATION_HELD", "1")]),
        "HELD=1 MODE=none JOBS=none ARGS=build"
    );
    let nested_bench = env
        .cmd()
        .env("PATH", &combined_path)
        .args(["-c", "4", "-q", "--", "cargo", "bench"])
        .output()
        .unwrap();
    assert!(
        nested_bench.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&nested_bench.stderr)
    );
    assert!(
        String::from_utf8_lossy(&nested_bench.stderr)
            .contains("[ration] warning: --exclusive ignored (already inside job #"),
        "stderr={}",
        String::from_utf8_lossy(&nested_bench.stderr)
    );
    assert!(
        String::from_utf8_lossy(&nested_bench.stdout).contains("ARGS=bench"),
        "stdout={}",
        String::from_utf8_lossy(&nested_bench.stdout)
    );
    let nested_bench_in_excl = env
        .cmd()
        .env("PATH", &combined_path)
        .args(["--exclusive", "-q", "--", "cargo", "bench"])
        .output()
        .unwrap();
    assert!(
        nested_bench_in_excl.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&nested_bench_in_excl.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&nested_bench_in_excl.stderr), "");
    assert!(
        String::from_utf8_lossy(&nested_bench_in_excl.stdout).contains("ARGS=bench"),
        "stdout={}",
        String::from_utf8_lossy(&nested_bench_in_excl.stdout)
    );

    // 6. Explicit opt-out (`RATION_BYPASS=1`) passes straight through,
    //    while `RATION_BYPASS=0` / empty still schedules through rationd.
    assert_eq!(
        run_shim(&["build"], &[("RATION_BYPASS", "1")]),
        "HELD=0 MODE=none JOBS=none ARGS=build"
    );
    assert_eq!(
        run_shim(&["build"], &[("RATION_BYPASS", "0")]),
        format!("HELD=1 MODE=shared JOBS={expected_budget_jobs} ARGS=build")
    );
    assert_eq!(
        run_shim(&["build"], &[("RATION_BYPASS", "")]),
        format!("HELD=1 MODE=shared JOBS={expected_budget_jobs} ARGS=build")
    );

    // 7. With daemon unreachable, `cargo bench` (exclusive) fails instead of running unscheduled,
    //    while `cargo build` (shared) falls back to real cargo.
    let long_sock = env.dir.join("a".repeat(120)).join("rationd.sock");
    let bench_fail = Command::new(&shim_cargo)
        .arg("bench")
        .env("PATH", &combined_path)
        .env("RATION_SOCKET", &long_sock)
        .env("RATION_CONFIG", env.dir.join("config.json"))
        .env_remove("RATION_HELD")
        .env_remove("RATION_BYPASS")
        .env_remove("RATION_SHIM_PID")
        .env_remove("RATION_SHIM_DEPTH")
        .output()
        .unwrap();
    assert_eq!(bench_fail.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&bench_fail.stdout), "");
    assert!(
        String::from_utf8_lossy(&bench_fail.stderr).contains("[ration] error:"),
        "stderr={}",
        String::from_utf8_lossy(&bench_fail.stderr)
    );
    let build_fallback = Command::new(&shim_cargo)
        .arg("build")
        .env("PATH", &combined_path)
        .env("RATION_SOCKET", &long_sock)
        .env("RATION_CONFIG", env.dir.join("config.json"))
        .env_remove("RATION_DEFAULT_CPUS")
        .env_remove("CARGO_BUILD_JOBS")
        .env_remove("RATION_HELD")
        .env_remove("RATION_BYPASS")
        .env_remove("RATION_SHIM_PID")
        .env_remove("RATION_SHIM_DEPTH")
        .output()
        .unwrap();
    assert!(build_fallback.status.success());
    assert_eq!(
        String::from_utf8_lossy(&build_fallback.stdout).trim(),
        "HELD=0 MODE=shared JOBS=none ARGS=build"
    );
}

#[test]
fn daemon_status_does_not_autostart_and_cargo_shim_works_inside_managed_job() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let env = TestEnv::new("shim-managed");

    // `ration daemon status` and `ration daemon stop` must not auto-start a stopped daemon.
    let stopped = env.cmd().args(["daemon", "status"]).output().unwrap();
    assert_eq!(stopped.status.code(), Some(3));
    assert!(!env.sock.exists(), "daemon status must not start daemon");

    let stop_idle = env.cmd().args(["daemon", "stop"]).output().unwrap();
    assert!(stop_idle.status.success());
    assert!(
        String::from_utf8_lossy(&stop_idle.stdout).contains("not running"),
        "stdout: {}",
        String::from_utf8_lossy(&stop_idle.stdout)
    );
    assert!(!env.sock.exists(), "daemon stop must not start daemon");

    // Verify `cargo` shim invoked inside a daemon-owned managed job works properly.
    let exec_dir = ExecDir::new("shim-managed");
    let shim_dir = exec_dir.0.join("shim-bin");
    let real_dir = exec_dir.0.join("real-bin");
    std::fs::create_dir_all(&shim_dir).unwrap();
    std::fs::create_dir_all(&real_dir).unwrap();

    symlink(&env.bin, shim_dir.join("cargo")).unwrap();
    let real_cargo = real_dir.join("cargo");
    std::fs::write(&real_cargo, "#!/bin/sh\necho \"REAL_CARGO $*\"\n").unwrap();
    let mut perms = std::fs::metadata(&real_cargo).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&real_cargo, perms).unwrap();

    let combined_path = format!(
        "{}:{}:/usr/bin:/bin",
        shim_dir.display(),
        real_dir.display()
    );
    let sub = env
        .cmd()
        .env("PATH", &combined_path)
        .args([
            "submit",
            "-c",
            "2",
            "--cwd",
            env.dir.to_str().unwrap(),
            "--json",
            "--shell",
            "cargo clean --quiet",
        ])
        .output()
        .unwrap();
    assert!(sub.status.success());
    let id = serde_json::from_slice::<Value>(&sub.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap();

    let wait = env
        .cmd()
        .args(["wait", &id.to_string(), "--json", "--timeout", "10"])
        .output()
        .unwrap();
    assert!(
        wait.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&wait.stdout),
        String::from_utf8_lossy(&wait.stderr)
    );
    let wj: Value = serde_json::from_slice(&wait.stdout).unwrap();
    assert_eq!(wj["job"]["exit_code"], 0);
    assert_eq!(
        wj["stdout_tail"].as_str().unwrap().trim(),
        "REAL_CARGO clean --quiet"
    );
}

#[test]
fn cargo_shim_allows_nested_cargo_invocations() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let env = TestEnv::new("shim-nested");
    let exec_dir = ExecDir::new("shim-nested");
    let shim_dir = exec_dir.0.join("shim-bin");
    let real_dir = exec_dir.0.join("real-bin");
    std::fs::create_dir_all(&shim_dir).unwrap();
    std::fs::create_dir_all(&real_dir).unwrap();

    let shim_cargo = shim_dir.join("cargo");
    symlink(&env.bin, &shim_cargo).unwrap();

    // Mock real `cargo`: when invoked with `xtask`, spawns a child `cargo --version`
    // (which resolves through `shim_dir/cargo` again, like `cargo xtask` / `trybuild` / `build.rs`).
    let real_cargo = real_dir.join("cargo");
    std::fs::write(
        &real_cargo,
        "#!/bin/sh\nif [ \"$1\" = \"xtask\" ]; then\n  inner=$(cargo --version)\n  echo \"XTASK_OK:$inner\"\nelse\n  echo \"REAL:$*\"\nfi\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&real_cargo).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&real_cargo, perms).unwrap();

    let combined_path = format!(
        "{}:{}:/usr/bin:/bin",
        shim_dir.display(),
        real_dir.display()
    );

    // 1. Passthrough (`cargo xtask`) spawning nested `cargo --version` must succeed.
    let out = Command::new(&shim_cargo)
        .arg("xtask")
        .env("PATH", &combined_path)
        .env("RATION_STATE_DIR", &env.dir)
        .env("RATION_SOCKET", &env.sock)
        .env("RATION_CONFIG", env.dir.join("config.json"))
        .env_remove("RATION_CPU_POOL")
        .env_remove("RATION_HELD")
        .env_remove("RATION_BYPASS")
        .env_remove("RATION_SHIM_PID")
        .env_remove("RATION_SHIM_DEPTH")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "nested cargo via passthrough failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "XTASK_OK:REAL:--version"
    );

    // 2. RATION_BYPASS=1 with nested `cargo` must also succeed.
    let out_bypass = Command::new(&shim_cargo)
        .arg("xtask")
        .env("PATH", &combined_path)
        .env("RATION_BYPASS", "1")
        .env_remove("RATION_SHIM_PID")
        .env_remove("RATION_SHIM_DEPTH")
        .output()
        .unwrap();
    assert!(
        out_bypass.status.success(),
        "nested cargo via RATION_BYPASS failed: stderr={}",
        String::from_utf8_lossy(&out_bypass.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_bypass.stdout).trim(),
        "XTASK_OK:REAL:--version"
    );
}
