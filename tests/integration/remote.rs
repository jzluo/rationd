use super::*;

#[test]
fn status_all_exits_1_when_a_host_fails() {
    let env = TestEnv::new("status-all");
    std::fs::write(
        env.dir.join("config.json"),
        r#"{"hosts":{"broken":{"ssh_target":"-invalid-target"}}}"#,
    )
    .unwrap();

    let text = env.run(&["status", "--all"]);
    assert_eq!(text.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&text.stdout).contains("broken (unreachable)"));

    let json = env.run(&["status", "--all", "--json"]);
    assert_eq!(json.status.code(), Some(1));
    let val: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert!(val["broken"]["error"].is_string(), "val={val}");
    assert!(val["local"]["daemon_pid"].is_u64(), "val={val}");
}

#[test]
fn remote_foreground_secrets_end_to_end_across_stdin_modes_and_large_payloads() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("ssh-sec");
    let remote_state = TestEnv::new("ssh-sec-r");
    let bin_root_guard = ExecDir::new("mock-ssh");
    let bin_root = &bin_root_guard.0;

    let argv_log = env.dir.join("ssh-argv.log");
    let count_file = env.dir.join("ssh-count");
    let fake_home = bin_root.join("remote-home");
    let tilde_bin_dir = fake_home.join("my bin");
    std::fs::create_dir_all(&tilde_bin_dir).unwrap();
    std::os::unix::fs::symlink(&env.bin, tilde_bin_dir.join("ration")).unwrap();

    // Realistic mock `ssh`: logs every invocation's argv, increments call counter, then
    // executes the remote command via `/bin/sh -c` pointed at the separate remote daemon state.
    let mock_ssh = bin_root.join("ssh");
    let ssh_script = format!(
        r#"#!/bin/sh
printf 'CALL: %s\n' "$*" >> '{argv_log}'
printf 'x' >> '{count_file}'
# Advance past options and `--` to `<target> <remote_cmd>`
while [ "$#" -gt 0 ]; do
    if [ "$1" = "--" ]; then
        shift
        break
    fi
    shift
done
target="$1"
remote_cmd="$2"
if [ "$target" = "fail-host" ]; then
    echo "ssh: connect to host fail-host: Connection refused" >&2
    exit 255
fi
export RATION_STATE_DIR='{remote_dir}'
export RATION_SOCKET='{remote_sock}'
export RATION_CONFIG='{remote_cfg}'
unset RATION_HELD RATION_JOB_ID RATION_BYPASS COPIED_SECRET SECRET_VAL BIG_SECRET
if [ "$target" = "tilde-host" ]; then
    export HOME='{fake_home}'
fi
# Start in a new session (no controlling tty), matching real sshd non-PTY execution.
# `exec` avoids a redundant dash child shell on Linux so SIGTERM reaches the remote command directly.
exec python3 -c 'import os, sys; os.setsid(); os.execv("/bin/sh", ["/bin/sh", "-c", "exec " + sys.argv[1]])' "$remote_cmd"
"#,
        argv_log = argv_log.display(),
        count_file = count_file.display(),
        remote_dir = remote_state.dir.display(),
        remote_sock = remote_state.sock.display(),
        remote_cfg = remote_state.dir.join("config.json").display(),
        fake_home = fake_home.display(),
    );
    std::fs::write(&mock_ssh, ssh_script).unwrap();
    std::fs::set_permissions(&mock_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_json = serde_json::json!({
        "hosts": {
            "mock-box": {
                "ssh_target": "mock-host",
                "ration_bin": env.bin.display().to_string()
            },
            "tilde-box": {
                "ssh_target": "tilde-host",
                "ration_bin": "~/my bin/ration"
            },
            "fail-box": {
                "ssh_target": "fail-host",
                "ration_bin": env.bin.display().to_string()
            }
        }
    });
    std::fs::write(
        env.dir.join("config.json"),
        serde_json::to_vec(&cfg_json).unwrap(),
    )
    .unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let mock_path = format!("{}:{orig_path}", bin_root.display());

    // 1. Single SSH call, explicit `-e` + copied `-e KEY`, piped binary+text stdin, secret absent from argv/ps.
    let secret1 = "s3cr3t_inline_'\"\\$!\nline2";
    let secret2 = "s3cr3t_copied_from_local_env";
    let mut child = env
        .cmd()
        .env("PATH", &mock_path)
        .env("COPIED_SECRET", secret2)
        .args([
            "-H",
            "mock-box",
            "-q",
            "-e",
            &format!("SECRET_VAL={secret1}"),
            "-e",
            "COPIED_SECRET",
            "--shell",
            "printf '%s|%s|' \"$SECRET_VAL\" \"$COPIED_SECRET\"; cat",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let binary_stdin = b"hello_pipe\n\x00\xfftail\n";
    child.stdin.take().unwrap().write_all(binary_stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut expected = format!("{secret1}|{secret2}|").into_bytes();
    expected.extend_from_slice(binary_stdin);
    assert_eq!(out.stdout, expected);
    assert_eq!(
        std::fs::read(&count_file).unwrap().len(),
        1,
        "remote foreground run with secrets must use a single SSH connection"
    );

    // 2. `/dev/null` stdin (exercises macOS XNU poll() returning POLLNVAL on /dev/null).
    let t0 = Instant::now();
    let devnull_out = env
        .cmd()
        .env("PATH", &mock_path)
        .args([
            "-H",
            "mock-box",
            "-q",
            "-e",
            "SECRET_VAL=devnull_secret",
            "--shell",
            "cat; printf 'DONE:%s' \"$SECRET_VAL\"",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        devnull_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&devnull_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&devnull_out.stdout),
        "DONE:devnull_secret"
    );
    assert!(t0.elapsed() < Duration::from_secs(5));

    // 3. Closed fd 0 (`<&-`) must not spin or hang.
    let closed_cmd = format!(
        "'{}' -H mock-box -q -e SECRET_VAL=closed_secret --shell 'cat; printf \"OK:%s\" \"$SECRET_VAL\"' <&-",
        env.bin.display()
    );
    let closed_out = env
        .cmd_for("/bin/sh")
        .env("PATH", &mock_path)
        .args(["-c", &closed_cmd])
        .output()
        .unwrap();
    assert!(
        closed_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&closed_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&closed_out.stdout),
        "OK:closed_secret"
    );

    // 4. Unclosed/slow piped stdin must not delay exit when the remote command finishes immediately.
    let t0 = Instant::now();
    let mut slow_stdin = env
        .cmd()
        .env("PATH", &mock_path)
        .args([
            "-H",
            "mock-box",
            "-q",
            "-e",
            "SECRET_VAL=fast_exit_secret",
            "--shell",
            "printf 'FAST:%s' \"$SECRET_VAL\"",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Deliberately keep stdin open in the parent while waiting for the remote command to exit.
    let _held_stdin = slow_stdin.stdin.take().unwrap();
    let slow_out = slow_stdin.wait_with_output().unwrap();
    assert!(slow_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&slow_out.stdout),
        "FAST:fast_exit_secret"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "remote run hung waiting for unclosed stdin: {:?}",
        t0.elapsed()
    );

    // 5. Large aggregate payload (two 55 KiB args + 70 KiB secret = >180 KiB, above pipe buffer
    //    and Linux's 128 KiB single-SSH-arg cap, while each individual arg/env stays <128 KiB).
    let big_secret = format!("BIG_{}", "Z".repeat(70_000));
    let big_arg_a = "A".repeat(55_000);
    let big_arg_b = "B".repeat(55_000);
    let big_out = env
        .cmd()
        .env("PATH", &mock_path)
        .env("BIG_SECRET", &big_secret)
        .args([
            "-H",
            "mock-box",
            "-q",
            "-e",
            "BIG_SECRET",
            "--",
            "/bin/sh",
            "-c",
            "printf 'LEN:%d:%d:%d' \"${#BIG_SECRET}\" \"${#1}\" \"${#2}\"",
            "_",
            &big_arg_a,
            &big_arg_b,
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        big_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&big_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&big_out.stdout),
        format!("LEN:{}:55000:55000", big_secret.len())
    );

    // 6. Immediate SSH failure with a huge >180 KiB payload must return exit 255 without pipe deadlock.
    let fail_out = env
        .cmd()
        .env("PATH", &mock_path)
        .env("BIG_SECRET", &big_secret)
        .args([
            "-H",
            "fail-box",
            "-q",
            "-e",
            "BIG_SECRET",
            "--",
            "/bin/sh",
            "-c",
            "echo never",
            "_",
            &big_arg_a,
            &big_arg_b,
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(fail_out.status.code(), Some(255));

    // 7. Interactive foreground PTY + backgrounded PTY (must not SIGTTIN-stop when backgrounded).
    let (mut pty_child, mut pty) =
        Pty::spawn(env.cmd_for("/bin/sh").env("PATH", &mock_path).arg("-i"));
    pty.send(&format!(
        "'{}' -H mock-box -q -e SECRET_VAL=pty_secret --shell 'echo READY; read line; echo \"GOT:$line:$SECRET_VAL\"'; echo STEP1_DONE\n",
        env.bin.display()
    ));
    pty.expect("READY\r");
    pty.send("typed_via_pty\n");
    pty.expect("GOT:typed_via_pty:pty_secret");
    pty.expect("STEP1_DONE\r");
    pty.send(&format!(
        "'{}' -H mock-box -q -e SECRET_VAL=bg_secret --shell 'echo BG:$SECRET_VAL' & wait; echo STEP2_DONE\n",
        env.bin.display()
    ));
    pty.expect("BG:bg_secret");
    pty.expect("STEP2_DONE\r");
    drop(pty);
    pty_child.wait().unwrap();

    // 8. `ration_bin` with leading `~/` and spaces expands on the remote side.
    let tilde_out = env
        .cmd()
        .env("PATH", &mock_path)
        .args([
            "-H",
            "tilde-box",
            "-q",
            "-e",
            "SECRET_VAL=tilde_secret",
            "--shell",
            "printf 'TILDE:%s' \"$SECRET_VAL\"",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        tilde_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&tilde_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&tilde_out.stdout),
        "TILDE:tilde_secret"
    );

    // 9. Remote `submit` with `-e SECRET` passes secret over `_rpc` stdin and keeps it out of argv and job JSON.
    let sub_out = env
        .cmd()
        .env("PATH", &mock_path)
        .args([
            "-H",
            "mock-box",
            "submit",
            "--json",
            "-e",
            "SECRET_VAL=submit_rpc_secret",
            "--shell",
            "printf 'SUB:%s' \"$SECRET_VAL\"",
        ])
        .output()
        .unwrap();
    assert!(
        sub_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&sub_out.stderr)
    );
    let sub_id = job_id(&sub_out);
    let wait_out = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["-H", "mock-box", "wait", &sub_id.to_string()])
        .output()
        .unwrap();
    assert!(wait_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&wait_out.stdout),
        "SUB:submit_rpc_secret"
    );

    let summary_json = std::fs::read_to_string(
        remote_state
            .dir
            .join("logs")
            .join(format!("job-{sub_id}.json")),
    )
    .unwrap();
    assert!(
        !summary_json.contains("submit_rpc_secret"),
        "secret leaked into persisted job summary JSON: {summary_json}"
    );

    // 10. Verify live `ps` of the remote job process tree does not expose secrets, and SIGTERM
    //     cancels cleanly without hanging the stdin relay thread.
    let ps_out = env
        .cmd()
        .env("PATH", &mock_path)
        .env("COPIED_SECRET", "ps_hidden_secret_999")
        .args([
            "-H",
            "mock-box",
            "-q",
            "-e",
            "COPIED_SECRET",
            "--shell",
            "ps -ax -o command= | grep -F ps_hidden_secret_999 | grep -v grep || echo PS_CLEAN",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(ps_out.status.success());
    assert_eq!(String::from_utf8_lossy(&ps_out.stdout).trim(), "PS_CLEAN");

    let cancel_marker = env.dir.join("remote-started");
    let mut running_remote = env
        .cmd()
        .env("PATH", &mock_path)
        .args([
            "-H",
            "mock-box",
            "-q",
            "-e",
            "SECRET_VAL=cancel_secret",
            "--shell",
            &format!("touch '{}'; sleep 30", cancel_marker.display()),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _kept_stdin = running_remote.stdin.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cancel_marker.exists() {
        assert!(Instant::now() < deadline, "remote job never started");
        thread::sleep(Duration::from_millis(20));
    }
    unsafe { libc::kill(running_remote.id() as libc::pid_t, libc::SIGTERM) };
    let cancelled_status = running_remote.wait().unwrap();
    drop(running_remote);
    assert_eq!(cancelled_status.code(), Some(128 + libc::SIGTERM));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st: Value =
            serde_json::from_slice(&remote_state.run(&["status", "--json"]).stdout).unwrap();
        if st["running"].as_array().is_some_and(|a| a.is_empty()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "remote slot stayed held after SIGTERM: {st}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    // 11. Hostile argv characters roundtrip intact across SSH framing without shell interpretation.
    let hostile_args = [
        "single'quote",
        "back\\slash",
        "bang!event",
        "line1\nline2",
        "$HOME",
        "`uname`",
        "trailing\\",
        "a\\\\b",
    ];
    let mut hostile_cmd = env.cmd();
    hostile_cmd
        .env("PATH", &mock_path)
        .args([
            "-H",
            "mock-box",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            r#"for a in "$@"; do printf '%s\0' "$a"; done"#,
            "_",
        ])
        .args(hostile_args)
        .stdin(Stdio::null());
    let hostile_out = hostile_cmd.output().unwrap();
    assert!(
        hostile_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&hostile_out.stderr)
    );
    let got_hostile: Vec<&str> = hostile_out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| std::str::from_utf8(s).unwrap())
        .collect();
    assert_eq!(got_hostile, hostile_args);

    // 12. Remote `status` and remote `submit` with relative `--cwd` + remote session env over SSH RPC.
    let rem_status = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["-H", "mock-box", "status", "--json"])
        .output()
        .unwrap();
    assert!(rem_status.status.success());
    let rem_snap: Value = serde_json::from_slice(&rem_status.stdout).unwrap();
    assert_eq!(rem_snap["max_cpus"], 4);

    let rpc_sub_dir = remote_state.dir.join("rpc-sub");
    std::fs::create_dir_all(&rpc_sub_dir).unwrap();
    let expected_rpc_sub = std::fs::canonicalize(&rpc_sub_dir).unwrap();
    let rem_cwd_sub = env
        .cmd()
        .current_dir(&remote_state.dir)
        .env("PATH", &mock_path)
        .env("REMOTE_SESSION_MARKER", "from-ssh-session")
        .args([
            "-H",
            "mock-box",
            "submit",
            "--json",
            "--cwd",
            "rpc-sub",
            "--shell",
            "printf '%s|%s' \"$PWD\" \"$REMOTE_SESSION_MARKER\"",
        ])
        .output()
        .unwrap();
    assert!(
        rem_cwd_sub.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&rem_cwd_sub.stderr)
    );
    let rem_cwd_id = job_id(&rem_cwd_sub);
    let rem_cwd_out = remote_state.wait_stdout(rem_cwd_id);
    let (got_dir, got_marker) = rem_cwd_out.trim().split_once('|').unwrap();
    assert_eq!(std::fs::canonicalize(got_dir).unwrap(), expected_rpc_sub);
    assert_eq!(got_marker, "from-ssh-session");

    // 13. Closing stdout (simulated SSH disconnect) cancels both a silent running and a queued remote job.
    let hup_pid_file = env.dir.join("hup-child.pid");
    let mut hup_running = env
        .cmd()
        .env("PATH", &mock_path)
        .args([
            "-H",
            "mock-box",
            "-q",
            "--",
            "/bin/sh",
            "-c",
            &format!(
                "echo $$ > '{0}.tmp'; mv '{0}.tmp' '{0}'; exec /bin/sleep 60",
                hup_pid_file.display()
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !hup_pid_file.exists() {
        assert!(Instant::now() < deadline, "remote hup child never started");
        thread::sleep(Duration::from_millis(20));
    }
    let hup_child_pid: libc::pid_t = std::fs::read_to_string(&hup_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    drop(hup_running.stdout.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    while hup_running.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "remote run did not exit after stdout closed"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_ne!(
        unsafe { libc::kill(hup_child_pid, 0) },
        0,
        "remote sleep child {hup_child_pid} stayed alive after stdout closed"
    );

    let holder_id =
        job_id(&remote_state.run(&["submit", "--exclusive", "--json", "--", "/bin/sleep", "30"]));
    let mut hup_queued = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["-H", "mock-box", "-q", "--", "/bin/sleep", "60"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st: Value =
            serde_json::from_slice(&remote_state.run(&["status", "--json"]).stdout).unwrap();
        if st["queued"].as_array().is_some_and(|a| a.len() == 1) {
            break;
        }
        assert!(Instant::now() < deadline, "remote job never queued");
        thread::sleep(Duration::from_millis(25));
    }
    drop(hup_queued.stdout.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    while hup_queued.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "queued remote run did not exit after stdout closed"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st: Value =
            serde_json::from_slice(&remote_state.run(&["status", "--json"]).stdout).unwrap();
        if st["queued"].as_array().is_some_and(|a| a.is_empty()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "queued remote job remained after stdout closed"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let _ = remote_state.run(&["cancel", &holder_id.to_string()]);

    // 14. Confirm `-T` is passed and no secret values appeared on any ssh command line.
    let logged_argv = std::fs::read_to_string(&argv_log).unwrap();
    assert!(
        logged_argv.contains("-T"),
        "expected -T in ssh argv:\n{logged_argv}"
    );
    for secret in [
        "s3cr3t_inline",
        "s3cr3t_copied_from_local_env",
        "devnull_secret",
        "closed_secret",
        "fast_exit_secret",
        "ZZZZZZZZ",
        "pty_secret",
        "bg_secret",
        "tilde_secret",
        "submit_rpc_secret",
        "ps_hidden_secret_999",
        "cancel_secret",
    ] {
        assert!(
            !logged_argv.contains(secret),
            "secret {secret:?} leaked onto ssh argv:\n{logged_argv}"
        );
    }
}
