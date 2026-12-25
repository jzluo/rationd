use super::*;

#[test]
fn missing_command_fails_fast_with_127_without_queueing() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("missing-cmd");

    // Missing command fails fast with 127 without even starting the daemon.
    let typo = env.run(&["--", "statsu"]);
    assert_eq!(typo.status.code(), Some(127));
    assert!(
        String::from_utf8_lossy(&typo.stderr).contains("[ration] error: command not found: statsu"),
        "stderr: {}",
        String::from_utf8_lossy(&typo.stderr)
    );
    assert!(
        !env.sock.exists(),
        "daemon should not start on missing command"
    );

    // Start the daemon, then verify missing commands leave no job in status.
    let init = env.run(&["status", "--json"]);
    assert!(init.status.success());

    let ex = env.run(&["--exclusive", "--", "no-such-ration-cmd"]);
    assert_eq!(ex.status.code(), Some(127));
    assert!(
        String::from_utf8_lossy(&ex.stderr)
            .contains("[ration] error: command not found: no-such-ration-cmd")
    );

    let exec_dir = ExecDir::new("missing-cmd-exec");
    let custom_dir = exec_dir.0.join("custom");
    let empty_dir = exec_dir.0.join("empty");
    std::fs::create_dir_all(&custom_dir).unwrap();
    std::fs::create_dir_all(&empty_dir).unwrap();
    let tool = custom_dir.join("custom_tool");
    std::fs::write(&tool, "#!/bin/sh\necho from_custom\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Missing with overridden --env PATH and missing relative to --cwd both fail without queueing.
    let bad_path = env.run(&[
        "-q",
        "--env",
        &format!("PATH={}", empty_dir.display()),
        "--",
        "echo",
        "hi",
    ]);
    assert_eq!(bad_path.status.code(), Some(127));
    let bad_rel = env.run(&[
        "-q",
        "--cwd",
        empty_dir.to_str().unwrap(),
        "--",
        "./custom_tool",
    ]);
    assert_eq!(bad_rel.status.code(), Some(127));

    let snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(snap["recent"].as_array().unwrap().len(), 0);
    assert_eq!(snap["running"].as_array().unwrap().len(), 0);
    assert_eq!(snap["queued"].as_array().unwrap().len(), 0);

    // Resolving via --env PATH and relative to --cwd succeeds.
    let via_path = env.run(&[
        "-q",
        "--env",
        &format!("PATH={}:/bin:/usr/bin", custom_dir.display()),
        "--",
        "custom_tool",
    ]);
    assert!(
        via_path.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&via_path.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&via_path.stdout).trim(),
        "from_custom"
    );

    let via_cwd = env.run(&[
        "-q",
        "--cwd",
        custom_dir.to_str().unwrap(),
        "--",
        "./custom_tool",
    ]);
    assert!(
        via_cwd.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&via_cwd.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&via_cwd.stdout).trim(),
        "from_custom"
    );

    // A spawn failure after the grant (e.g. non-existent --cwd under --exclusive, which defers
    // cwd preflight in case an active job creates it) releases the lease and exits 127.
    let bad_cwd = env.run(&[
        "-q",
        "--exclusive",
        "--cwd",
        &exec_dir.0.join("no-such-dir").display().to_string(),
        "--",
        "/bin/echo",
        "hi",
    ]);
    assert_eq!(bad_cwd.status.code(), Some(127));
    assert!(
        String::from_utf8_lossy(&bad_cwd.stderr).contains("does not exist"),
        "stderr={}",
        String::from_utf8_lossy(&bad_cwd.stderr)
    );
}

#[test]
fn unknown_subcommand_is_rejected_without_executing() {
    let env = TestEnv::new("unknown-subcmd");
    let marker = env.dir.join("should-not-exist");

    let out = env.run(&["touch", marker.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown subcommand 'touch'"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!marker.exists(), "bare unknown subcommand must not execute");
    assert!(
        !env.sock.exists(),
        "daemon should not start on unknown subcommand"
    );

    let remote_typo = env.run(&["-H", "dev-server", "statsu"]);
    assert_eq!(remote_typo.status.code(), Some(2));
    let remote_err = String::from_utf8_lossy(&remote_typo.stderr);
    assert!(
        remote_err.contains("unknown subcommand 'statsu'")
            && remote_err.contains("ration -H dev-server -- statsu"),
        "stderr: {remote_err}"
    );

    // Explicit forms still execute commands.
    assert!(env.run(&["--", "true"]).status.success());
    assert!(env.run(&["run", "--", "true"]).status.success());
    assert!(env.run(&["-q", "true"]).status.success());
}

#[test]
fn unknown_config_keys_warn_and_keep_valid_settings() {
    let env = TestEnv::new("cfg-warn");
    std::fs::write(
        env.dir.join("config.json"),
        r#"{"max_cpu": 2, "max_cpus": 3, "default_cpus": 1}"#,
    )
    .unwrap();

    let out = env
        .cmd()
        .env_remove("RATION_MAX_CPUS")
        .env_remove("RATION_DEFAULT_CPUS")
        .arg("config")
        .output()
        .unwrap();
    assert!(out.status.success());
    let cfg: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(cfg["max_cpus"], 3);
    assert_eq!(cfg["default_cpus"], 1);
    assert!(cfg["max_mem"].is_string(), "expected max_mem string: {cfg}");
    assert!(
        cfg.get("max_mem_mb").is_none(),
        "unexpected max_mem_mb key: {cfg}"
    );
    assert!(
        cfg.get("cpu_pool_spec").is_none(),
        "unexpected cpu_pool_spec key: {cfg}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        err.matches("unknown key 'max_cpu'").count(),
        1,
        "stderr={err}"
    );
    assert!(!env.sock.exists(), "ration config must not start a daemon");

    // Start daemon with RATION_MAX_CPUS=4, then check `ration config` notes the drift on stderr.
    assert!(env.run(&["-q", "--", "true"]).status.success());
    let drift = env
        .cmd()
        .env_remove("RATION_MAX_CPUS")
        .env_remove("RATION_DEFAULT_CPUS")
        .arg("config")
        .output()
        .unwrap();
    assert!(drift.status.success());
    let drift_cfg: Value = serde_json::from_slice(&drift.stdout).unwrap();
    assert_eq!(drift_cfg["max_cpus"], 3);
    let drift_err = String::from_utf8_lossy(&drift.stderr);
    assert!(
        drift_err.contains("ration daemon stop") && drift_err.contains("max_cpus=4"),
        "expected running-daemon diff note on stderr, got: {drift_err}"
    );

    // `default_cpus: 0` (env or file) is preserved as an explicit unrationed opt-out,
    // invalid env vars warn, and `ration config` reports `default_cpus` drift against the running daemon.
    let zero_and_invalid = env
        .cmd()
        .env("RATION_MAX_CPUS", "abc")
        .env("RATION_DEFAULT_CPUS", "0")
        .env("RATION_IDLE_SECS", "nope")
        .env("RATION_SHARED_QOS", "bogus")
        .env("RATION_CPU_QUOTA", "maybe")
        .arg("config")
        .output()
        .unwrap();
    assert!(zero_and_invalid.status.success());
    let zcfg: Value = serde_json::from_slice(&zero_and_invalid.stdout).unwrap();
    assert_eq!(
        zcfg["default_cpus"], 0,
        "default_cpus=0 must be preserved: {zcfg}"
    );
    assert_eq!(
        zcfg["cpu_quota"],
        cfg!(target_os = "linux"),
        "invalid RATION_CPU_QUOTA must fall back to default: {zcfg}"
    );
    assert_eq!(
        zcfg.get("effective_cpu_quota").is_some(),
        cfg!(target_os = "linux"),
        "effective_cpu_quota should only be present on Linux: {zcfg}"
    );
    let zerr = String::from_utf8_lossy(&zero_and_invalid.stderr);
    for expected in [
        "RATION_MAX_CPUS",
        "RATION_IDLE_SECS",
        "RATION_SHARED_QOS",
        "RATION_CPU_QUOTA",
        "default_cpus=1",
    ] {
        assert!(
            zerr.contains(expected),
            "missing {expected:?} in stderr={zerr}"
        );
    }

    let bad_wait = env
        .cmd()
        .env("RATION_MAX_WAIT", "notanumber")
        .args(["-q", "--", "true"])
        .output()
        .unwrap();
    assert!(bad_wait.status.success());
    assert!(
        String::from_utf8_lossy(&bad_wait.stderr).contains("RATION_MAX_WAIT"),
        "stderr={}",
        String::from_utf8_lossy(&bad_wait.stderr)
    );

    // `default_cpus: 0` in config.json is also preserved as an explicit opt-out.
    std::fs::write(env.dir.join("config.json"), r#"{"default_cpus": 0}"#).unwrap();
    let file_zero = env
        .cmd()
        .env_remove("RATION_DEFAULT_CPUS")
        .arg("config")
        .output()
        .unwrap();
    assert!(file_zero.status.success());
    let fcfg: Value = serde_json::from_slice(&file_zero.stdout).unwrap();
    assert_eq!(
        fcfg["default_cpus"], 0,
        "file default_cpus=0 must be preserved: {fcfg}"
    );
}

#[test]
fn cli_flags_help_and_local_only_host_rejections() {
    let env = TestEnv::new("cli-edges");

    for args in [
        &["-H", "remote", "daemon", "status"][..],
        &["--host=remote", "config"][..],
        &["-H", "remote", "shim", "status"][..],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("local-only"), "args={args:?} stderr={err}");
    }

    // Empty -H/--host is rejected as a usage error everywhere.
    for args in [
        &["-H", "", "--", "true"][..],
        &["--host=", "--", "true"][..],
        &["status", "-H", ""][..],
        &["submit", "-H", "", "--", "true"][..],
        &["wait", "1", "-H", ""][..],
        &["logs", "1", "-H", ""][..],
        &["cancel", "1", "-H", ""][..],
        &["budget", "-H", ""][..],
        &["pause", "-H", ""][..],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("empty"), "args={args:?} stderr={err}");
    }

    let run_json = env.run(&["run", "--json", "--", "true"]);
    assert_eq!(run_json.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&run_json.stderr).contains("--json"));
    assert_eq!(
        env.run(&["shim", "status", "cargo", "extra"]).status.code(),
        Some(2)
    );
    assert_eq!(env.run(&["shim", "status", "rustc"]).status.code(), Some(1));
    assert_eq!(env.run(&["budget", "4"]).status.code(), Some(2));
    assert_eq!(env.run(&["daemon", "--foreground"]).status.code(), Some(2));

    for sub in ["daemon", "shim", "config"] {
        let out = env.run(&[sub, "--help"]);
        assert!(out.status.success(), "{sub} --help failed");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("USAGE:"),
            "{sub} --help missing USAGE"
        );
    }

    let sub_dir = env.dir.join("eq-cwd");
    std::fs::create_dir(&sub_dir).unwrap();
    let sub_canon = std::fs::canonicalize(&sub_dir).unwrap();
    let eq = env.run(&[
        "-q",
        &format!("--cwd={}", sub_dir.display()),
        "--env=FOO=a=b",
        "--label=eq-test",
        "--priority=1",
        "--shell=echo $PWD $FOO",
    ]);
    assert!(
        eq.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&eq.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&eq.stdout).trim(),
        format!("{} a=b", sub_canon.display())
    );

    // Arguments after `--` or after the command name are not rewritten as ration flags.
    let passthrough = env.run(&["-q", "/bin/echo", "--cwd=/untouched"]);
    assert!(passthrough.status.success());
    assert_eq!(
        String::from_utf8_lossy(&passthrough.stdout).trim(),
        "--cwd=/untouched"
    );
}

#[test]
fn cli_short_clusters_per_subcommand_help_and_conflicts() {
    let env = TestEnv::new("cli-lexopt");

    // Attached and clustered short flags (`-c4`, `-xq`).
    let attached = env.run(&[
        "-c4",
        "-q",
        "/bin/sh",
        "-c",
        "echo $RATION_MODE:$RATION_CPUS",
    ]);
    assert!(
        attached.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&attached.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&attached.stdout).trim(), "shared:4");

    let clustered = env.run(&["-xq", "--", "/bin/sh", "-c", "echo $RATION_MODE"]);
    assert!(
        clustered.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&clustered.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&clustered.stdout).trim(),
        "exclusive"
    );
    assert_eq!(String::from_utf8_lossy(&clustered.stderr), "");

    // Per-subcommand `--help` prints only that subcommand's help, not the global help.
    let status_help = env.run(&["status", "--help"]);
    assert!(status_help.status.success());
    let sh = String::from_utf8_lossy(&status_help.stdout);
    assert!(sh.contains("ration status") && sh.contains("--watch") && sh.contains("-a, --all"));
    assert!(
        !sh.contains("ENVIRONMENT:"),
        "subcommand help printed global help:\n{sh}"
    );

    let submit_help = env.run(&["submit", "--help"]);
    assert!(submit_help.status.success());
    let smh = String::from_utf8_lossy(&submit_help.stdout);
    assert!(smh.contains("ration submit") && smh.contains("--json"));
    assert!(
        !smh.contains("ENVIRONMENT:"),
        "subcommand help printed global help:\n{smh}"
    );

    // Conflicting inputs and invalid flag values exit 2 with `[ration] error:`.
    for args in [
        &["--shell", "echo hi", "echo", "extra"][..],
        &["--shell", "echo hi", "--", "echo", "extra"][..],
        &["submit", "--shell", "echo hi", "--", "true"][..],
        &["status", "--all", "-H", "remote"][..],
        &["-H", "remote", "status", "--all"][..],
        &["status", "--watch", "--json"][..],
        &["status", "-w", "0.5", "--json"][..],
        &["status", "-w", "500ms", "--json"][..],
        &["--lock", "", "--", "true"][..],
        &["--lock", "gpu0,", "--", "true"][..],
        &["--lock", "a,,b", "--", "true"][..],
        &["--time-limit", "0", "--", "true"][..],
        &["--time-limit", "0s", "--", "true"][..],
        &["--max-wait", "1h30", "--", "true"][..],
        &["wait", "1", "-t", "5x"][..],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.starts_with("[ration] error:"),
            "args={args:?} stderr={err:?}"
        );
    }

    // Human durations are accepted on --time-limit, --max-wait, RATION_MAX_WAIT, and wait --timeout.
    let dur_run = env
        .cmd()
        .env("RATION_MAX_WAIT", "1m")
        .args([
            "-q",
            "--time-limit",
            "1m",
            "--max-wait",
            "30s",
            "--",
            "/bin/echo",
            "dur_ok",
        ])
        .output()
        .unwrap();
    assert!(
        dur_run.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dur_run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&dur_run.stdout).trim(), "dur_ok");

    let dur_sub = env.run(&[
        "submit",
        "--id-only",
        "--time-limit",
        "1h30m",
        "--",
        "/bin/echo",
        "sub_dur",
    ]);
    assert!(
        dur_sub.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dur_sub.stderr)
    );
    let dur_id = String::from_utf8_lossy(&dur_sub.stdout).trim().to_string();
    let dur_wait = env.run(&["wait", &dur_id, "-t", "10s"]);
    assert!(
        dur_wait.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dur_wait.stderr)
    );
    assert!(String::from_utf8_lossy(&dur_wait.stdout).contains("sub_dur"));

    let watch_dur_conflict = env.run(&["status", "-w", "500ms", "--json"]);
    assert_eq!(watch_dur_conflict.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&watch_dur_conflict.stderr)
            .contains("--watch cannot be combined with --json"),
        "stderr={}",
        String::from_utf8_lossy(&watch_dur_conflict.stderr)
    );

    let wa = env.run(&["status", "-wa"]);
    assert_eq!(wa.status.code(), Some(2));
    let wa_err = String::from_utf8_lossy(&wa.stderr);
    assert!(
        wa_err.contains("invalid --watch interval 'a'")
            && wa_err.contains("-aw")
            && wa_err.contains("-a -w"),
        "stderr={wa_err}"
    );
}

#[test]
fn cli_config_preflight_relative_cwd_and_shim_status_fixes() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("mf");

    // 1. Flags before subcommands are rejected instead of executing `/usr/bin/wait` or `submit`.
    for args in [
        &["-q", "wait", "5"][..],
        &["-c", "4", "submit", "--", "true"][..],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("options must come after subcommand"),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(env.run(&["-q", "--", "true"]).status.success());

    // 2. `ration config` output round-trips `shared_qos` cleanly, and malformed config exits non-zero
    //    and blocks `-H` host resolution.
    let cfg_ok = env.run(&["config"]);
    assert!(cfg_ok.status.success());
    let cfg_val: Value = serde_json::from_slice(&cfg_ok.stdout).unwrap();
    assert_eq!(cfg_val["shared_qos"], "none"); // TestEnv sets RATION_SHARED_QOS=none
    assert!(cfg_val["effective_shared_qos"].is_string());

    std::fs::write(env.dir.join("config.json"), "{ invalid json").unwrap();
    let cfg_bad = env.run(&["config"]);
    assert!(
        !cfg_bad.status.success(),
        "ration config must exit non-zero on invalid JSON"
    );
    let remote_bad = env.run(&["-H", "some-alias", "status"]);
    assert!(!remote_bad.status.success());
    assert!(
        String::from_utf8_lossy(&remote_bad.stderr).contains("invalid configuration"),
        "stderr={}",
        String::from_utf8_lossy(&remote_bad.stderr)
    );
    // Malformed config must fail closed for both shared and exclusive runs (never falling back).
    assert!(env.run(&["daemon", "stop"]).status.success());
    for args in [&["--", "true"][..], &["--exclusive", "--", "true"][..]] {
        let start_bad = env.run(args);
        assert!(
            !start_bad.status.success(),
            "run {args:?} must fail closed on malformed config.json"
        );
        let err = String::from_utf8_lossy(&start_bad.stderr);
        assert!(
            err.contains("invalid configuration") && !err.contains("running without scheduling"),
            "args={args:?} stderr={err}"
        );
    }
    let _ = std::fs::remove_file(env.dir.join("config.json"));

    // 3. `ration --exclusive -- ./built_bin` skips preflight so it waits for an active build creating `./built_bin`.
    let exec_dir = ExecDir::new("preflight-build");
    let built_bin = exec_dir.0.join("built_bin");
    let builder = env
        .cmd()
        .args([
            "-q",
            "--shell",
            &format!(
                "sleep 0.3; printf '#!/bin/sh\\necho BUILT_OK\\n' > '{0}.tmp'; chmod 755 '{0}.tmp'; mv '{0}.tmp' '{0}'",
                built_bin.display()
            ),
        ])
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(80));
    let runner_out = env.run(&["-q", "--exclusive", "--", built_bin.to_str().unwrap()]);
    assert!(
        runner_out.status.success(),
        "exclusive run of path created by running build failed: stderr={}",
        String::from_utf8_lossy(&runner_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&runner_out.stdout).trim(),
        "BUILT_OK"
    );
    assert!(builder.wait_with_output().unwrap().status.success());

    // 4. Relative RATION_STATE_DIR survives `--cwd subdir` for nested `ration` detection.
    let sub = env.dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let nested_rel = Command::new(&env.bin)
        .current_dir(&env.dir)
        .env("RATION_STATE_DIR", "./s")
        .env("RATION_CONFIG", env.dir.join("config.json"))
        .env_remove("RATION_SOCKET")
        .env("RATION_SHARED_QOS", "none")
        .args([
            "-q",
            "--exclusive",
            "--cwd",
            "sub",
            "--",
            env.bin.to_str().unwrap(),
            "-q",
            "--exclusive",
            "--",
            "/bin/echo",
            "NESTED_REL_OK",
        ])
        .output()
        .unwrap();
    assert!(
        nested_rel.status.success(),
        "nested run after relative RATION_STATE_DIR + --cwd failed/deadlocked: stderr={}",
        String::from_utf8_lossy(&nested_rel.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&nested_rel.stdout).trim(),
        "NESTED_REL_OK"
    );
    let _ = Command::new(&env.bin)
        .current_dir(&env.dir)
        .env("RATION_STATE_DIR", "./s")
        .env("RATION_CONFIG", env.dir.join("config.json"))
        .env_remove("RATION_SOCKET")
        .args(["daemon", "stop", "--force"])
        .output();

    // 5. Nonblocking `ration wait <child> --timeout 0` inside a parent job must time out (124), not deadlock.
    let bin = env.bin.display();
    let probe_wait = env.run(&[
        "-q",
        "--exclusive",
        "--shell",
        &format!(
            "cid=$('{bin}' submit --id-only -- /bin/echo child_after); '{bin}' wait \"$cid\" --timeout 0; rc=$?; '{bin}' cancel \"$cid\" >/dev/null 2>&1; exit $rc"
        ),
    ]);
    assert_eq!(
        probe_wait.status.code(),
        Some(124),
        "expected timeout 124 instead of deadlock: stderr={}",
        String::from_utf8_lossy(&probe_wait.stderr)
    );

    // 6. `ration shim status` reports PATH precedence and broken symlink state.
    let shim_dir = env.dir.join("shim_bin");
    assert!(
        env.run(&[
            "shim",
            "install",
            "cargo",
            "--dir",
            shim_dir.to_str().unwrap()
        ])
        .status
        .success()
    );
    let st_inactive = env
        .cmd()
        .env("PATH", "/usr/bin:/bin")
        .args([
            "shim",
            "status",
            "cargo",
            "--dir",
            shim_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&st_inactive.stdout).contains("PATH: inactive"),
        "stdout={}",
        String::from_utf8_lossy(&st_inactive.stdout)
    );
    let fake_cargo_exec = ExecDir::new("fake-cargo");
    let fake_cargo_dir = fake_cargo_exec.0.clone();
    let fake_cargo = fake_cargo_dir.join("cargo");
    std::fs::write(&fake_cargo, "#!/bin/sh\necho real\n").unwrap();
    std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let st_shadowed = env
        .cmd()
        .env(
            "PATH",
            format!(
                "{}:{}:/usr/bin:/bin",
                fake_cargo_dir.display(),
                shim_dir.display()
            ),
        )
        .args([
            "shim",
            "status",
            "cargo",
            "--dir",
            shim_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&st_shadowed.stdout).contains("PATH: shadowed"),
        "stdout={}",
        String::from_utf8_lossy(&st_shadowed.stdout)
    );
    let broken_dir = env.dir.join("broken_shim");
    std::fs::create_dir_all(&broken_dir).unwrap();
    std::os::unix::fs::symlink("/nonexistent/path/to/ration", broken_dir.join("cargo")).unwrap();
    let st_broken = env.run(&[
        "shim",
        "status",
        "cargo",
        "--dir",
        broken_dir.to_str().unwrap(),
    ]);
    assert!(
        String::from_utf8_lossy(&st_broken.stdout).contains("cargo: broken"),
        "stdout={}",
        String::from_utf8_lossy(&st_broken.stdout)
    );
}

#[test]
fn parse_guards_catch_builtins_env_assignments_and_misplaced_flags() {
    let env = TestEnv::new("parse-guards");

    // Shell builtins as argv[0] fail fast with accurate hints (`unset` must not suggest `--env`).
    for (args, must_have, must_not_have) in [
        (
            &["--", "cd", "/tmp"][..],
            &["shell builtin", "--cwd", "--shell"][..],
            &[][..],
        ),
        (
            &["--", "export", "FOO=1"][..],
            &["shell builtin", "--env", "--shell"][..],
            &[][..],
        ),
        (
            &["--", "unset", "FOO"][..],
            &["shell builtin", "--shell"][..],
            &["--env"][..],
        ),
        (
            &["submit", "--", "source", "venv/bin/activate"][..],
            &["shell builtin", "--shell"][..],
            &[][..],
        ),
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        for sub in must_have {
            assert!(
                err.contains(sub),
                "args={args:?} missing {sub:?} in stderr={err}"
            );
        }
        for sub in must_not_have {
            assert!(
                !err.contains(sub),
                "args={args:?} unexpectedly contained {sub:?} in stderr={err}"
            );
        }
    }

    // Ration long flags accidentally placed after `--` fail before queueing.
    for args in [
        &["--", "--cwd", "/tmp", "true"][..],
        &["submit", "--", "--shell", "echo hi"][..],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("must come before '--'"),
            "args={args:?} stderr={err}"
        );
    }

    // Leading KEY=VALUE env assignment redacts the value (no secret leakage).
    let env_assign = env.run(&["--", "API_TOKEN=super_secret_42", "python3", "train.py"]);
    assert_eq!(env_assign.status.code(), Some(2));
    let env_err = String::from_utf8_lossy(&env_assign.stderr);
    assert!(
        env_err.contains("API_TOKEN=...")
            && env_err.contains("-e API_TOKEN=<value>")
            && env_err.contains("--shell")
            && !env_err.contains("super_secret_42"),
        "stderr={env_err}"
    );

    // Quoted `"VAR=val cmd"` redacts the value and points to `--shell` / `-e KEY=<value> -- <cmd>`.
    let quoted_assign = env.run(&["--", "API_TOKEN=super_secret_42 cargo test"]);
    assert_eq!(quoted_assign.status.code(), Some(2));
    let qa_err = String::from_utf8_lossy(&quoted_assign.stderr);
    assert!(
        qa_err.contains("API_TOKEN=...")
            && qa_err.contains("--shell")
            && !qa_err.contains("super_secret_42")
            && !qa_err.contains("cargo test"),
        "stderr={qa_err}"
    );

    // `submit --max-wait` clarifies that `wait -t` does not cancel the job.
    let sub_mw = env.run(&["submit", "--max-wait", "5m", "--", "true"]);
    assert_eq!(sub_mw.status.code(), Some(2));
    let sub_mw_err = String::from_utf8_lossy(&sub_mw.stderr);
    assert!(
        sub_mw_err.contains("only supported by 'run'")
            && sub_mw_err.contains("ration wait -t")
            && sub_mw_err.contains("without cancelling"),
        "stderr={sub_mw_err}"
    );

    // `follow --full` gives the conflict error instead of "unknown flag".
    let fol_full = env.run(&["follow", "1", "--full"]);
    assert_eq!(fol_full.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&fol_full.stderr).contains("--full cannot be combined"),
        "stderr={}",
        String::from_utf8_lossy(&fol_full.stderr)
    );
}

#[test]
fn cwd_validation_defers_for_serialized_jobs_and_reports_clear_errors() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("cwd-check");

    // Missing and non-directory `--cwd` fail fast with exit 127 and clear `--cwd` guidance.
    let missing_dir = env.dir.join("does-not-exist");
    let bad_cwd = env.run(&["--cwd", missing_dir.to_str().unwrap(), "--", "true"]);
    assert_eq!(bad_cwd.status.code(), Some(127));
    let bad_cwd_err = String::from_utf8_lossy(&bad_cwd.stderr);
    assert!(
        bad_cwd_err.contains("does not exist") && bad_cwd_err.contains("--cwd"),
        "stderr={bad_cwd_err}"
    );

    let reg_file = env.dir.join("not-a-dir");
    std::fs::write(&reg_file, "x").unwrap();
    let file_cwd = env.run(&["--cwd", reg_file.to_str().unwrap(), "--", "true"]);
    assert_eq!(file_cwd.status.code(), Some(127));
    let file_cwd_err = String::from_utf8_lossy(&file_cwd.stderr);
    assert!(
        file_cwd_err.contains("is not a directory") && file_cwd_err.contains("--cwd"),
        "stderr={file_cwd_err}"
    );

    // Non-traversable directory (mode 0444) fails cleanly with `--cwd` when running unprivileged.
    if unsafe { libc::geteuid() } != 0 {
        let noexec_dir = env.dir.join("no-traverse");
        std::fs::create_dir(&noexec_dir).unwrap();
        std::fs::set_permissions(&noexec_dir, std::fs::Permissions::from_mode(0o444)).unwrap();
        let perm_cwd = env.run(&["--cwd", noexec_dir.to_str().unwrap(), "--", "true"]);
        let _ = std::fs::set_permissions(&noexec_dir, std::fs::Permissions::from_mode(0o755));
        assert_eq!(perm_cwd.status.code(), Some(127));
        let perm_err = String::from_utf8_lossy(&perm_cwd.stderr);
        assert!(
            perm_err.contains("cannot access working directory") && perm_err.contains("--cwd"),
            "stderr={perm_err}"
        );
    }

    // Serialized `--lock` job defers `--cwd` validation so a running lock holder can create it.
    let gen_dir = env.dir.join("gen-by-lock");
    let creator_started = env.dir.join("creator.started");
    let creator_gate = env.dir.join("creator.gate");
    let creator = job_id(&env.run(&[
        "submit",
        "--lock",
        "genlock",
        "--json",
        "--shell",
        &format!(
            "touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done; mkdir -p '{}'",
            creator_started.display(),
            creator_gate.display(),
            gen_dir.display()
        ),
    ]));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !creator_started.exists() {
        assert!(Instant::now() < deadline, "creator never started");
        thread::sleep(Duration::from_millis(20));
    }

    let gen_dir_clone = gen_dir.clone();
    let mut waiter_cmd = env.cmd();
    waiter_cmd.args([
        "-q",
        "--lock",
        "genlock",
        "--cwd",
        gen_dir_clone.to_str().unwrap(),
        "--shell",
        "pwd",
    ]);
    let waiter_handle = thread::spawn(move || waiter_cmd.output().unwrap());
    thread::sleep(Duration::from_millis(120));
    std::fs::write(&creator_gate, "").unwrap();

    let waiter_out = waiter_handle.join().unwrap();
    assert!(
        waiter_out.status.success(),
        "deferred --lock --cwd failed: stderr={}",
        String::from_utf8_lossy(&waiter_out.stderr)
    );
    let expected_gen = std::fs::canonicalize(&gen_dir).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&waiter_out.stdout).trim(),
        expected_gen.display().to_string()
    );
    assert!(
        env.run(&["wait", &creator.to_string(), "--timeout", "10"])
            .status
            .success()
    );
}

#[test]
fn spawn_errors_give_shell_hint_without_misdiagnosing_shebangs() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("spawn-hints");

    // Shell operators suggest `--shell` ONLY (must not advise splitting `&&` after `--`).
    let op_fg = env.run(&["--", "echo hi && echo bye"]);
    assert_eq!(op_fg.status.code(), Some(127));
    let op_err = String::from_utf8_lossy(&op_fg.stderr);
    assert!(
        op_err.contains("command not found")
            && op_err.contains("--shell")
            && !op_err.contains("split arguments"),
        "stderr={op_err}"
    );

    // Whitespace without shell operators suggests `--shell` or splitting args.
    let ws_fg = env.run(&["--", "pytest -n 4"]);
    assert_eq!(ws_fg.status.code(), Some(127));
    let ws_err = String::from_utf8_lossy(&ws_fg.stderr);
    assert!(
        ws_err.contains("--shell") && ws_err.contains("split arguments"),
        "stderr={ws_err}"
    );

    // Post-grant deferred foreground spawn (`--after`) also prints the `--shell` hint.
    let ok_dep = job_id(&env.run(&["submit", "--json", "--", "true"]));
    assert!(
        env.run(&["wait", &ok_dep.to_string(), "--timeout", "10"])
            .status
            .success()
    );
    let deferred = env.run(&["--after", &ok_dep.to_string(), "--", "echo hi && echo bye"]);
    assert_eq!(deferred.status.code(), Some(127));
    let def_err = String::from_utf8_lossy(&deferred.stderr);
    assert!(
        def_err.contains("--shell") && !def_err.contains("split arguments"),
        "stderr={def_err}"
    );

    // Submitted job with quoted pipeline gets the `--shell` hint (and exercises `_qos` on macOS
    // when RATION_SHARED_QOS=auto).
    let qos_env = TestEnv::new("qos-hint");
    let sub_out = qos_env
        .cmd()
        .env("RATION_SHARED_QOS", "auto")
        .args(["submit", "--json", "--", "echo hi && echo bye"])
        .output()
        .unwrap();
    let quoted_id = job_id(&sub_out);
    let quoted_wait = qos_env
        .cmd()
        .env("RATION_SHARED_QOS", "auto")
        .args(["wait", &quoted_id.to_string(), "--timeout", "10"])
        .output()
        .unwrap();
    assert_eq!(quoted_wait.status.code(), Some(127));
    let quoted_sub_err = String::from_utf8_lossy(&quoted_wait.stderr);
    assert!(
        quoted_sub_err.contains("--shell") && !quoted_sub_err.contains("split arguments"),
        "stderr={quoted_sub_err}"
    );

    // An existing executable script with a missing `#!` interpreter must NOT falsely say
    // `command not found`. The exit code is 127, or 1 when `systemd-run` executes the script.
    let exec_dir = ExecDir::new("bad-shebang");
    let script = exec_dir.0.join("broken.sh");
    std::fs::write(&script, "#!/nonexistent/interp_xyz\necho hi\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let shebang_fg = env.run(&["-q", "--", script.to_str().unwrap()]);
    assert!(!shebang_fg.status.success());
    let shebang_err = String::from_utf8_lossy(&shebang_fg.stderr).to_lowercase();
    assert!(
        shebang_err.contains("failed to execute") && !shebang_err.contains("command not found"),
        "stderr={shebang_err}"
    );
}

#[test]
fn local_not_found_hints_remote_hosts_without_polluting_json_or_finished_cancel() {
    let env = TestEnv::new("host-hints");

    // Unknown local IDs point to `-H <host>` and list configured hosts.
    for args in [
        &["wait", "9999"][..],
        &["logs", "9999"][..],
        &["follow", "9999"][..],
        &["cancel", "9999"][..],
        &["submit", "--after", "9999", "--", "true"][..],
    ] {
        let out = env
            .cmd()
            .env("RATION_HOSTS", "devbox,gpu-box")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "args={args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("not found")
                && err.contains("on local")
                && err.contains("-H <host>")
                && err.contains("devbox")
                && err.contains("gpu-box"),
            "args={args:?} stderr={err}"
        );
    }

    // Remote follow (`RATION_REMOTE_HOST`) reports the remote host name, never `on local`.
    let remote_fol = env
        .cmd()
        .env("RATION_REMOTE_HOST", "devbox")
        .env("RATION_HOSTS", "wrong-remote")
        .args(["logs", "9999", "-f"])
        .output()
        .unwrap();
    assert!(!remote_fol.status.success());
    let rf_err = String::from_utf8_lossy(&remote_fol.stderr);
    assert!(
        rf_err.contains("job #9999 not found on devbox")
            && !rf_err.contains("on local")
            && !rf_err.contains("wrong-remote"),
        "stderr={rf_err}"
    );

    // Cancelling an already-finished local job reports `already finished` instead of `-H <host>`.
    let done_id = job_id(&env.run(&["submit", "--json", "--", "true"]));
    assert!(
        env.run(&["wait", &done_id.to_string(), "--timeout", "10"])
            .status
            .success()
    );
    let cancel_done = env
        .cmd()
        .env("RATION_HOSTS", "devbox")
        .args(["cancel", &done_id.to_string()])
        .output()
        .unwrap();
    assert!(!cancel_done.status.success());
    let cd_err = String::from_utf8_lossy(&cancel_done.stderr);
    assert!(
        cd_err.contains("already finished (completed)") && !cd_err.contains("-H <host>"),
        "stderr={cd_err}"
    );

    // Multi-job `wait --json` prints the `-H` hint to stderr while keeping JSON `error` clean.
    let multi = env
        .cmd()
        .env("RATION_HOSTS", "devbox")
        .args(["wait", "9998", "9999", "--json"])
        .output()
        .unwrap();
    assert!(!multi.status.success());
    let multi_err = String::from_utf8_lossy(&multi.stderr);
    assert!(
        multi_err.contains("-H <host>") && multi_err.contains("devbox"),
        "stderr={multi_err}"
    );
    let multi_json: Value = serde_json::from_slice(&multi.stdout).unwrap();
    assert_eq!(multi_json[0]["error"], "job #9998 not found");
    assert_eq!(multi_json[1]["error"], "job #9999 not found");
}

#[test]
fn broken_pipe_on_stdout_exits_141_without_panic() {
    use std::os::fd::FromRawFd;

    let closed_stdout = || {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe {
            libc::close(fds[0]);
            Stdio::from_raw_fd(fds[1])
        }
    };

    let env = TestEnv::new("broken-pipe");
    let id = job_id(
        &env.cmd()
            .env("RATION_CPU_QUOTA", "0")
            .args([
                "submit",
                "--json",
                "--shell",
                "printf 'line1\\nline2\\nline3\\n'",
            ])
            .output()
            .unwrap(),
    );
    assert!(
        env.run(&["wait", &id.to_string(), "--timeout", "10"])
            .status
            .success()
    );

    let id_str = id.to_string();
    for args in [
        &["logs", &id_str][..],
        &["wait", &id_str][..],
        &["status"][..],
        &["status", "-w", "0.2"][..],
    ] {
        let out = env
            .cmd()
            .args(args)
            .stdout(closed_stdout())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(141),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "args={args:?} unexpected stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn watch_quits_on_q_and_restores_the_terminal() {
    let env = TestEnv::new("pty-watch-q");
    // A new pty has no size, and watch mode needs one to enable the alternate screen and key input.
    let script = format!(
        "stty rows 24 cols 80; '{}' status -w 60; echo code=$?; read w; echo got=$w",
        env.bin.display()
    );
    let (mut child, mut pty) = Pty::spawn(env.cmd_for("/bin/sh").args(["-c", &script]));
    pty.expect("\x1b[?1049h");
    pty.expect("refreshing every 60s");
    pty.send("q");
    pty.expect("\x1b[?1049l");
    pty.expect("code=0");
    // Line input and echo work again.
    pty.send("typed\n");
    pty.expect("typed\r\n");
    pty.expect("got=typed");
    assert!(child.wait().unwrap().success());
}

#[test]
fn offline_status_and_non_tty_watch_report_host_load_without_starting_daemon() {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    let env = TestEnv::new("offline-load");

    // 1. Offline `ration status --json` populates valid `host_load` without starting a daemon.
    let json_out = env.run(&["status", "--json"]);
    assert!(
        json_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    assert!(
        !env.sock.exists(),
        "ration status --json must not auto-start daemon"
    );
    let snap: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(snap["daemon_pid"], 0);
    let load = &snap["host_load"];
    let cpu_total = load["cpu_total"]
        .as_u64()
        .expect("missing host_load.cpu_total");
    let cpu_busy = load["cpu_busy"]
        .as_f64()
        .expect("missing host_load.cpu_busy");
    assert!(cpu_total > 0, "load={load}");
    assert!(
        (0.0..=cpu_total as f64).contains(&cpu_busy),
        "cpu_busy out of range: load={load}"
    );
    let scope = load["scope"].as_str().expect("missing host_load.scope");
    assert!(matches!(scope, "host" | "container"), "scope={scope}");
    let mem_total = load["mem_total_mb"]
        .as_u64()
        .expect("missing host_load.mem_total_mb");
    let mem_used = load["mem_used_mb"]
        .as_u64()
        .expect("missing host_load.mem_used_mb");
    assert!(mem_total > 0 && mem_used <= mem_total, "load={load}");

    // 2. Offline human-readable `ration status` prints the live load line without starting a daemon.
    let text_out = env.run(&["status"]);
    assert!(
        text_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    assert!(
        !env.sock.exists(),
        "ration status must not auto-start daemon"
    );
    let text = String::from_utf8_lossy(&text_out.stdout);
    let expected_label = if scope == "container" {
        "container load:"
    } else {
        "host load:"
    };
    assert!(
        text.contains(expected_label) && text.contains("CPUs") && text.contains("RAM"),
        "expected live load line in offline status:\n{text}"
    );

    // 3. Non-TTY `ration status -w 0.2` renders live load lines across frames without starting a daemon.
    let mut watch = env
        .cmd()
        .args(["status", "-w", "0.2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = watch.stdout.take().unwrap();
    let mut captured = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while captured.matches(expected_label).count() < 2 {
        assert!(
            Instant::now() < deadline,
            "non-TTY watch did not emit 2 load frames; output={captured:?}"
        );
        let mut pfd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, 100) } > 0 {
            let mut buf = [0u8; 4096];
            let n = stdout.read(&mut buf).unwrap();
            assert!(n > 0, "watch closed stdout early; output={captured:?}");
            captured.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }
    drop(stdout);
    let exit = watch.wait().unwrap();
    assert!(
        exit.code() == Some(141) || exit.success(),
        "unexpected non-TTY watch exit: {exit:?}"
    );
    assert!(
        !captured.contains('\x1b'),
        "non-TTY watch emitted ANSI escapes: {captured:?}"
    );
    assert!(
        !env.sock.exists(),
        "ration status -w must not auto-start daemon while offline"
    );
}
