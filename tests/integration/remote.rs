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

fn write_mock_ssh(dir: &std::path::Path, remote_state: &TestEnv, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;

    let mock_ssh = dir.join("ssh");
    let script = format!(
        r#"#!/bin/sh
raw_args="$*"
while [ "$#" -gt 0 ]; do
    if [ "$1" = "--" ]; then
        shift
        break
    fi
    shift
done
target="$1"
remote_cmd="$2"
export RATION_STATE_DIR='{remote_dir}'
export RATION_SOCKET='{remote_sock}'
export RATION_CONFIG='{remote_cfg}'
unset RATION_HELD RATION_JOB_ID RATION_BYPASS
{body}
"#,
        remote_dir = remote_state.dir.display(),
        remote_sock = remote_state.sock.display(),
        remote_cfg = remote_state.dir.join("config.json").display(),
    );
    std::fs::write(&mock_ssh, script).unwrap();
    std::fs::set_permissions(&mock_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let orig_path = std::env::var("PATH").unwrap_or_default();
    format!("{}:{orig_path}", dir.display())
}

fn wait_child_bounded(
    child: &mut std::process::Child,
    timeout: Duration,
    label: &str,
) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{label} hung past {timeout:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn read_pid_file(path: &std::path::Path) -> libc::pid_t {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn assert_pids_reaped(pids: &[libc::pid_t], label: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while pids.iter().any(|&pid| unsafe { libc::kill(pid, 0) } == 0) {
        assert!(
            Instant::now() < deadline,
            "{label}: process(es) {pids:?} lingered"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn watch_reuses_ssh_and_recovers_after_kill() {
    let env = TestEnv::new("watch-ssh");
    let remote_state = TestEnv::new("watch-ssh-r");
    let bin_root = ExecDir::new("mock-watch-ssh");

    let argv_log = env.dir.join("ssh-argv.log");
    let count_file = env.dir.join("ssh-count");
    let pid_file = env.dir.join("remote-rpc.pid");
    let proxy_pid_file = env.dir.join("proxy.pid");

    let mock_path = write_mock_ssh(
        &bin_root.0,
        &remote_state,
        &format!(
            r#"printf 'CALL: %s\n' "$raw_args" >> '{argv_log}'
printf '%s\n' "$$" > '{pid_file}'
# Emulate an ssh ProxyCommand child holding stderr open in ssh's process group.
/bin/sleep 30 <&- >/dev/null &
printf '%s\n' "$!" > '{proxy_pid_file}'
printf 'x' >> '{count_file}'
# Simulate hostile profile banners (Response-shaped JSON + unterminated non-UTF-8 Latin-1 0xe9).
printf '{{"type":"login"}}\n'
printf '{{"type":"ok","message":"fake banner"}}\n'
printf 'Welcome \351 %s: ' "$target"
exec /bin/sh -c "exec $remote_cmd""#,
            argv_log = argv_log.display(),
            count_file = count_file.display(),
            pid_file = pid_file.display(),
            proxy_pid_file = proxy_pid_file.display(),
        ),
    );
    let cfg_json = serde_json::json!({
        "hosts": {
            "mock-box": {
                "ssh_target": "mock-host",
                "ration_bin": env.bin.display().to_string(),
                "ssh_args": [
                    "-A", "-X",
                    "-o", "ForwardAgent=yes",
                    "-o", "ControlMaster=auto",
                    "-o", "BatchMode=no",
                    "-o", "LogLevel=QUIET"
                ]
            }
        }
    });
    std::fs::write(
        env.dir.join("config.json"),
        serde_json::to_vec(&cfg_json).unwrap(),
    )
    .unwrap();

    // 1. Color-enabled TTY watch reuses a single SSH connection across live job updates.
    let script = format!(
        "stty rows 24 cols 100; '{}' status --all -w 0.2; echo code=$?",
        env.bin.display()
    );
    let (mut child, mut pty) = Pty::spawn(
        env.cmd_for("/bin/sh")
            .env("PATH", &mock_path)
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .args(["-c", &script]),
    );
    pty.expect("\x1b[?1049h");
    pty.expect("mock-box");
    pty.expect("not running");

    let job = job_id(&remote_state.run(&[
        "submit",
        "--json",
        "--label",
        "watch-reuse-job",
        "--",
        "/bin/sleep",
        "30",
    ]));
    pty.expect("watch-reuse-job");
    assert!(
        remote_state
            .run(&["cancel", &job.to_string()])
            .status
            .success()
    );
    pty.expect("cancelled");
    assert_eq!(
        std::fs::read(&count_file).unwrap().len(),
        1,
        "status --all -w must reuse a single SSH connection across refreshes"
    );

    // Verify watch SSH option precedence: security/batch/ControlMaster/LogLevel guards precede
    // ssh_args (blocking user LogLevel=QUIET), and `-a -x` follow user `-A`/`-X`.
    let watch_argv = std::fs::read_to_string(&argv_log).unwrap();
    let watch_call = watch_argv
        .lines()
        .find(|l| l.contains("--persistent"))
        .unwrap();
    let user_agent = watch_call.find("ForwardAgent=yes").unwrap();
    for opt in [
        "ClearAllForwardings=yes",
        "ForwardX11=no",
        "ForwardAgent=no",
        "ControlMaster=no",
        "BatchMode=yes",
        "LogLevel=ERROR",
    ] {
        let pos = watch_call
            .find(opt)
            .unwrap_or_else(|| panic!("missing {opt} in:\n{watch_call}"));
        assert!(
            pos < user_agent,
            "{opt} must precede ssh_args:\n{watch_call}"
        );
    }
    assert!(
        watch_call.find(" -A ").unwrap() < watch_call.find(" -a -x ").unwrap(),
        "-a -x must follow user -A:\n{watch_call}"
    );

    // 2. Kill the established remote session mid-watch and verify automatic reconnect + reuse.
    let first_pid = read_pid_file(&pid_file);
    unsafe { libc::kill(first_pid, libc::SIGKILL) };
    pty.expect("(unreachable)");
    pty.expect("retrying in 2s");
    pty.expect("idle");

    let second_pid = read_pid_file(&pid_file);
    let second_proxy_pid = read_pid_file(&proxy_pid_file);
    assert_ne!(first_pid, second_pid);

    pty.send("q");
    pty.expect("\x1b[?1049l");
    pty.expect("code=0");
    assert!(child.wait().unwrap().success());
    assert_eq!(std::fs::read(&count_file).unwrap().len(), 2);
    assert_pids_reaped(&[second_pid, second_proxy_pid], "TTY watch q quit");

    // 3. Persistent `_rpc` rejects non-status requests.
    let mut rpc = env
        .cmd()
        .args(["_rpc", "--persistent"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        rpc.stdin
            .take()
            .unwrap()
            .write_all(b"{\"op\":\"ping\"}\n")
            .unwrap();
    }
    let rpc_out = rpc.wait_with_output().unwrap();
    assert!(rpc_out.status.success());
    let rpc_stdout = String::from_utf8_lossy(&rpc_out.stdout);
    assert!(
        rpc_stdout.contains("persistent rpc only supports status requests"),
        "expected persistent _rpc rejection, got: {rpc_stdout:?}"
    );
}

#[test]
fn watch_signal_and_pipe_cleanup() {
    let env = TestEnv::new("watch-sig");
    let remote_state = TestEnv::new("watch-sig-r");
    let bin_root = ExecDir::new("mock-sig-ssh");

    let count_file = env.dir.join("ssh-count");
    let pid_file = env.dir.join("remote-rpc.pid");
    let proxy_pid_file = env.dir.join("proxy.pid");

    let mock_path = write_mock_ssh(
        &bin_root.0,
        &remote_state,
        &format!(
            r#"printf '%s\n' "$$" > '{pid_file}'
/bin/sleep 30 <&- >/dev/null &
printf '%s\n' "$!" > '{proxy_pid_file}'
printf 'x' >> '{count_file}'
exec /bin/sh -c "exec $remote_cmd""#,
            count_file = count_file.display(),
            pid_file = pid_file.display(),
            proxy_pid_file = proxy_pid_file.display(),
        ),
    );
    let cfg_json = serde_json::json!({
        "hosts": {
            "mock-box": {
                "ssh_target": "mock-host",
                "ration_bin": env.bin.display().to_string(),
            }
        }
    });
    std::fs::write(
        env.dir.join("config.json"),
        serde_json::to_vec(&cfg_json).unwrap(),
    )
    .unwrap();

    // Start remote daemon with a 2000-byte label so rendered frames exceed 1024 bytes for the
    // partially drained stdout pipe test below (exercising PIPE_BUF == 512 on macOS).
    let long_label = "x".repeat(2000);
    assert!(
        remote_state
            .run(&["-q", "--label", &long_label, "--", "true"])
            .status
            .success()
    );

    // 1. TTY watch leaves alternate screen and reaps SSH + ProxyCommand on SIGHUP (129),
    // even when launched with inherited SIGCHLD = SIG_IGN.
    let mut hup_cmd = env.cmd();
    hup_cmd
        .env("PATH", &mock_path)
        .env("TERM", "xterm-256color")
        .args(["status", "-H", "mock-box", "-w", "0.2"]);
    unsafe {
        use std::os::unix::process::CommandExt;
        hup_cmd.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let (mut hup_child, mut hup_pty) = Pty::spawn_sized(&mut hup_cmd, 24, 100);
    hup_pty.expect("mock-box");
    hup_pty.expect("idle");
    let hup_rpc_pid = read_pid_file(&pid_file);
    let hup_proxy_pid = read_pid_file(&proxy_pid_file);
    unsafe { libc::kill(hup_child.id() as libc::pid_t, libc::SIGHUP) };
    hup_pty.expect("\x1b[?1049l");
    drop(hup_pty);
    assert_eq!(
        wait_child_bounded(&mut hup_child, Duration::from_secs(5), "TTY watch SIGHUP").code(),
        Some(129)
    );
    assert_pids_reaped(&[hup_rpc_pid, hup_proxy_pid], "TTY watch SIGHUP");

    // 2. TTY watch leaves alternate screen and reaps SSH + ProxyCommand on Ctrl-C (130).
    let mut int_cmd = env.cmd();
    int_cmd
        .env("PATH", &mock_path)
        .env("TERM", "xterm-256color")
        .args(["status", "-H", "mock-box", "-w", "0.2"]);
    unsafe {
        use std::os::unix::process::CommandExt;
        int_cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        });
    }
    let (mut int_child, mut int_pty) = Pty::spawn_sized(&mut int_cmd, 24, 100);
    int_pty.expect("mock-box");
    int_pty.expect("idle");
    let int_rpc_pid = read_pid_file(&pid_file);
    let int_proxy_pid = read_pid_file(&proxy_pid_file);
    int_pty.send("\x03");
    int_pty.expect("\x1b[?1049l");
    drop(int_pty);
    assert_eq!(
        wait_child_bounded(&mut int_child, Duration::from_secs(5), "TTY watch Ctrl-C").code(),
        Some(130)
    );
    assert_pids_reaped(&[int_rpc_pid, int_proxy_pid], "TTY watch Ctrl-C");

    // 3. `nohup` (inherited SIGHUP = SIG_IGN) survives SIGHUP and exits 143 on SIGTERM.
    let mut nohup_cmd = env.cmd();
    nohup_cmd
        .args(["status", "-w", "0.1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        use std::os::unix::process::CommandExt;
        nohup_cmd.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut nohup_watch = nohup_cmd.spawn().unwrap();
    thread::sleep(Duration::from_millis(150));
    unsafe { libc::kill(nohup_watch.id() as libc::pid_t, libc::SIGHUP) };
    thread::sleep(Duration::from_millis(250));
    assert!(
        nohup_watch.try_wait().unwrap().is_none(),
        "watch under nohup (SIGHUP=SIG_IGN) died on SIGHUP"
    );
    unsafe { libc::kill(nohup_watch.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(
        wait_child_bounded(
            &mut nohup_watch,
            Duration::from_secs(5),
            "nohup watch SIGTERM"
        )
        .code(),
        Some(143)
    );

    // 4. Non-TTY piped watch emits complete frames and reaps SSH + ProxyCommand on BrokenPipe (141).
    let mut piped = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["status", "--all", "-w", "0.2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut piped_out = piped.stdout.take().unwrap();
    let mut captured = String::new();
    let read_deadline = Instant::now() + Duration::from_secs(5);
    while !(captured.contains("mock-box") && captured.contains("local")) {
        use std::os::fd::AsRawFd;
        assert!(
            Instant::now() < read_deadline,
            "piped watch never printed both hosts; output={captured:?}"
        );
        let mut pfd = libc::pollfd {
            fd: piped_out.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, 100) } > 0 {
            let mut chunk = [0u8; 4096];
            let n = std::io::Read::read(&mut piped_out, &mut chunk).unwrap();
            assert!(
                n > 0,
                "piped watch closed stdout early; output={captured:?}"
            );
            captured.push_str(&String::from_utf8_lossy(&chunk[..n]));
        }
    }
    let piped_pid = read_pid_file(&pid_file);
    let piped_proxy_pid = read_pid_file(&proxy_pid_file);
    drop(piped_out);
    assert_eq!(
        wait_child_bounded(&mut piped, Duration::from_secs(5), "piped watch BrokenPipe").code(),
        Some(141)
    );
    assert_pids_reaped(&[piped_pid, piped_proxy_pid], "piped watch BrokenPipe");

    // 5. Redirecting non-TTY watch stdout to /dev/null stays alive and exits 143 on SIGTERM.
    let mut devnull_watch = env
        .cmd()
        .args(["status", "-w", "0.1"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(250));
    assert!(
        devnull_watch.try_wait().unwrap().is_none(),
        "status -w >/dev/null exited unexpectedly"
    );
    unsafe { libc::kill(devnull_watch.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(
        wait_child_bounded(
            &mut devnull_watch,
            Duration::from_secs(5),
            "devnull watch SIGTERM"
        )
        .code(),
        Some(143)
    );

    // 6. Partially drained stdout pipe (512 < free = 1024 < frame ~2100 < 4096) terminates
    // promptly on SIGTERM and reaps ssh + ProxyCommand without blocking in `write(2)`.
    let (read_fd, write_fd) = unsafe {
        use std::os::fd::{FromRawFd, OwnedFd};
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
        for fd in fds {
            assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        }
        (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
    };
    {
        use std::os::fd::AsRawFd;
        let rfd = read_fd.as_raw_fd();
        let wfd = write_fd.as_raw_fd();
        let flags = unsafe { libc::fcntl(wfd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(wfd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let fill = [b' '; 4096];
        while unsafe { libc::write(wfd, fill.as_ptr().cast(), fill.len()) } > 0 {}
        let one = [b' '; 1];
        while unsafe { libc::write(wfd, one.as_ptr().cast(), 1) } > 0 {}
        assert_eq!(unsafe { libc::fcntl(wfd, libc::F_SETFL, flags) }, 0);
        // Drain exactly 1024 bytes so poll(POLLOUT) reports writable on macOS (PIPE_BUF == 512),
        // while a single >1024-byte write would block.
        let mut drain = [0u8; 1024];
        let mut drained = 0;
        while drained < drain.len() {
            let n = unsafe {
                libc::read(
                    rfd,
                    drain[drained..].as_mut_ptr().cast(),
                    drain.len() - drained,
                )
            };
            assert!(n > 0);
            drained += n as usize;
        }
    }
    let before_count = std::fs::read(&count_file).unwrap().len();
    let mut blocked_watch = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["status", "--all", "-w", "0.1"])
        .stdout(Stdio::from(write_fd))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let connect_deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read(&count_file).unwrap().len() <= before_count {
        assert!(
            Instant::now() < connect_deadline,
            "partial-pipe watch never spawned remote ssh"
        );
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(250));
    let blocked_rpc_pid = read_pid_file(&pid_file);
    let blocked_proxy_pid = read_pid_file(&proxy_pid_file);
    unsafe { libc::kill(blocked_watch.id() as libc::pid_t, libc::SIGTERM) };
    let term_status = wait_child_bounded(
        &mut blocked_watch,
        Duration::from_secs(5),
        "partial-pipe watch SIGTERM",
    );
    drop(read_fd);
    assert_eq!(term_status.code(), Some(143));
    assert_pids_reaped(
        &[blocked_rpc_pid, blocked_proxy_pid],
        "partial-pipe watch SIGTERM",
    );
}

#[test]
fn watch_backoff_flapping_and_silent_exit255() {
    let env = TestEnv::new("watch-backoff");
    let remote_state = TestEnv::new("watch-backoff-r");
    let bin_root = ExecDir::new("mock-backoff-ssh");

    let flaky_count = env.dir.join("flaky-count");
    let proxy_notfound_count = env.dir.join("proxy-notfound-count");
    let profile_perm_count = env.dir.join("profile-perm-count");
    let silent_count = env.dir.join("silent-count");
    let flap_count = env.dir.join("flap-count");
    let fail_gate = env.dir.join("fail.gate");
    let proxy_gate = env.dir.join("proxy.gate");
    let profile_gate = env.dir.join("profile.gate");
    std::fs::write(&fail_gate, "fail").unwrap();
    std::fs::write(&proxy_gate, "fail").unwrap();
    std::fs::write(&profile_gate, "fail").unwrap();

    let mock_path = write_mock_ssh(
        &bin_root.0,
        &remote_state,
        &format!(
            r#"case "$target" in
flaky-host)
    printf 'x' >> '{flaky_count}'
    if [ -f '{fail_gate}' ]; then
        echo "ssh: connect to host flaky-host: Connection refused" >&2
        exit 255
    fi
    exec /bin/sh -c "exec $remote_cmd"
    ;;
proxy-notfound-host)
    # Transient exit 255 containing "not found" must NOT trigger permanent missing-binary stop.
    printf 'x' >> '{proxy_notfound_count}'
    if [ -f '{proxy_gate}' ]; then
        echo "ProxyCommand: upstream host not found" >&2
        exit 255
    fi
    exec /bin/sh -c "exec $remote_cmd"
    ;;
profile-perm-host)
    # Non-255 exit with "Permission denied." from remote profile noise must retry, not fatal-stop.
    printf 'x' >> '{profile_perm_count}'
    if [ -f '{profile_gate}' ]; then
        echo "Permission denied." >&2
        exit 1
    fi
    exec /bin/sh -c "exec $remote_cmd"
    ;;
silent-host)
    # Pre-handshake exit 255 with empty stderr (e.g. `-q` or `-E`) must start at 15s backoff.
    printf 'x' >> '{silent_count}'
    exit 255
    ;;
flap-host)
    # Serves 1 persistent reply then prints a mid-session plaintext notice and drops:
    # must treat as transient (escalate 2s -> 4s), not fatal version skew.
    printf 'x' >> '{flap_count}'
    echo "stale profile warning" >&2
    head -n 1 | /bin/sh -c "exec $remote_cmd"
    printf '\nSession terminated for maintenance\n'
    echo "Connection to flap-host closed by remote host." >&2
    exit 255
    ;;
esac
exit 255"#,
            flaky_count = flaky_count.display(),
            proxy_notfound_count = proxy_notfound_count.display(),
            profile_perm_count = profile_perm_count.display(),
            silent_count = silent_count.display(),
            flap_count = flap_count.display(),
            fail_gate = fail_gate.display(),
            proxy_gate = proxy_gate.display(),
            profile_gate = profile_gate.display(),
        ),
    );
    let cfg_json = serde_json::json!({
        "hosts": {
            "flaky-box": { "ssh_target": "flaky-host", "ration_bin": env.bin.display().to_string() },
            "proxy-box": { "ssh_target": "proxy-notfound-host", "ration_bin": env.bin.display().to_string() },
            "profile-box": { "ssh_target": "profile-perm-host", "ration_bin": env.bin.display().to_string() },
            "silent-box": { "ssh_target": "silent-host", "ration_bin": env.bin.display().to_string() },
            "flap-box": { "ssh_target": "flap-host", "ration_bin": env.bin.display().to_string() },
        }
    });
    std::fs::write(
        env.dir.join("config.json"),
        serde_json::to_vec(&cfg_json).unwrap(),
    )
    .unwrap();

    let spawn_watch_pty = |host: &str| {
        let script = format!(
            "stty rows 24 cols 100; '{}' status -H {host} -w 0.2; echo code=$?",
            env.bin.display()
        );
        Pty::spawn(
            env.cmd_for("/bin/sh")
                .env("PATH", &mock_path)
                .env("TERM", "xterm-256color")
                .env_remove("NO_COLOR")
                .args(["-c", &script]),
        )
    };

    // 1. Transient failure backs off (2s), then recovers and reuses SSH.
    let (mut flaky_child, mut flaky_pty) = spawn_watch_pty("flaky-box");
    flaky_pty.expect("(unreachable)");
    flaky_pty.expect("retrying in 2s");
    let fails_before_heal = std::fs::read(&flaky_count).unwrap().len();
    std::fs::remove_file(&fail_gate).unwrap();
    flaky_pty.expect("not running");
    let count_after_heal = std::fs::read(&flaky_count).unwrap().len();
    assert!(count_after_heal > fails_before_heal);
    thread::sleep(Duration::from_millis(500));
    flaky_pty.send("q");
    flaky_pty.expect("code=0");
    assert!(flaky_child.wait().unwrap().success());
    assert_eq!(std::fs::read(&flaky_count).unwrap().len(), count_after_heal);

    // 2. Transient proxy "not found" (exit 255) and non-255 "Permission denied." both retry.
    for (host, gate, count_file) in [
        ("proxy-box", &proxy_gate, &proxy_notfound_count),
        ("profile-box", &profile_gate, &profile_perm_count),
    ] {
        let (mut child, mut pty) = spawn_watch_pty(host);
        pty.expect("retrying in 2s");
        std::fs::remove_file(gate).unwrap();
        pty.expect("not running");
        pty.send("q");
        pty.expect("code=0");
        assert!(child.wait().unwrap().success());
        assert!(std::fs::read(count_file).unwrap().len() >= 2);
    }

    // 3. Silent pre-handshake exit 255 starts with a 15s backoff.
    let (mut silent_child, mut silent_pty) = spawn_watch_pty("silent-box");
    silent_pty.expect("(unreachable)");
    silent_pty.expect("retrying in 15s");
    thread::sleep(Duration::from_millis(500));
    silent_pty.send("q");
    silent_pty.expect("code=0");
    assert!(silent_child.wait().unwrap().success());
    assert_eq!(std::fs::read(&silent_count).unwrap().len(), 1);

    // 4. Flapping 1-reply drop (with mid-session non-JSON stdout) escalates backoff (2s -> 4s).
    let (mut flap_child, mut flap_pty) = spawn_watch_pty("flap-box");
    flap_pty.expect("retrying in 2s");
    flap_pty.expect("retrying in 4s");
    flap_pty.send("q");
    flap_pty.expect("code=0");
    assert!(flap_child.wait().unwrap().success());
    assert_eq!(std::fs::read(&flap_count).unwrap().len(), 2);
}

#[test]
fn watch_fatal_stop_idle_cpu_and_mid_interval_flush() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("watch-fatal");
    let remote_state = TestEnv::new("watch-fatal-r");
    let bin_root = ExecDir::new("mock-fatal-ssh");

    let auth_count = env.dir.join("auth-count");
    let auth_dot_count = env.dir.join("auth-dot-count");
    let missing_count = env.dir.join("missing-count");
    let skew_count = env.dir.join("skew-count");
    let revoke_gate = env.dir.join("revoke.gate");
    std::fs::write(&revoke_gate, "allow-first").unwrap();

    let fake_skew_bin = bin_root.0.join("ration-skew");
    std::fs::write(
        &fake_skew_bin,
        "#!/bin/sh\nread _line\nprintf '{\"type\":\"future_variant\",\"x\":1}\\n'\ncat >/dev/null\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_skew_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mock_path = write_mock_ssh(
        &bin_root.0,
        &remote_state,
        &format!(
            r#"case "$target" in
auth-host)
    printf 'x' >> '{auth_count}'
    echo "Permission denied (publickey)." >&2
    exit 255
    ;;
auth-dot-host)
    printf 'x' >> '{auth_dot_count}'
    echo "Permission denied." >&2
    exit 255
    ;;
missing-host)
    printf 'x' >> '{missing_count}'
    echo "sh: ration: not found" >&2
    exit 127
    ;;
skew-host)
    printf 'x' >> '{skew_count}'
    exec /bin/sh -c "exec $remote_cmd"
    ;;
revoke-host)
    # Serves 1 reply then exits so reconnect hits fatal auth mid-interval in non-TTY watch.
    if [ -f '{revoke_gate}' ]; then
        rm -f '{revoke_gate}'
        head -n 1 | /bin/sh -c "exec $remote_cmd"
        exit 255
    fi
    echo "Permission denied (publickey)." >&2
    exit 255
    ;;
esac
exit 255"#,
            auth_count = auth_count.display(),
            auth_dot_count = auth_dot_count.display(),
            missing_count = missing_count.display(),
            skew_count = skew_count.display(),
            revoke_gate = revoke_gate.display(),
        ),
    );
    let cfg_json = serde_json::json!({
        "hosts": {
            "auth-box": { "ssh_target": "auth-host", "ration_bin": env.bin.display().to_string() },
            "auth-dot-box": { "ssh_target": "auth-dot-host", "ration_bin": env.bin.display().to_string() },
            "missing-box": { "ssh_target": "missing-host", "ration_bin": env.bin.display().to_string() },
            "skew-box": { "ssh_target": "skew-host", "ration_bin": fake_skew_bin.display().to_string() },
            "revoke-box": { "ssh_target": "revoke-host", "ration_bin": env.bin.display().to_string() },
        }
    });
    std::fs::write(
        env.dir.join("config.json"),
        serde_json::to_vec(&cfg_json).unwrap(),
    )
    .unwrap();

    // 1. Single-host fatal TTY watch stops after 1 attempt and stays idle (no 100% CPU busy-spin).
    let auth_script = format!(
        "stty rows 24 cols 100; '{}' status -H auth-box -w 0.2; echo code=$?",
        env.bin.display()
    );
    let (mut auth_child, mut auth_pty) = Pty::spawn(
        env.cmd_for("/bin/sh")
            .env("PATH", &mock_path)
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .args(["-c", &auth_script]),
    );
    auth_pty.expect("(unreachable)");
    auth_pty.expect("stopped retrying");
    thread::sleep(Duration::from_millis(800));
    auth_pty.send("q");
    auth_pty.expect("code=0");
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let mut wstatus: libc::c_int = 0;
    assert_eq!(
        unsafe { libc::wait4(auth_child.id() as libc::pid_t, &mut wstatus, 0, &mut ru) },
        auth_child.id() as libc::pid_t
    );
    let _ = auth_child.try_wait();
    let cpu_secs = ru.ru_utime.tv_sec as f64
        + ru.ru_utime.tv_usec as f64 / 1e6
        + ru.ru_stime.tv_sec as f64
        + ru.ru_stime.tv_usec as f64 / 1e6;
    assert!(
        cpu_secs < 0.4,
        "fatal TTY watch busy-spun: used {cpu_secs:.3}s CPU over 0.8s idle wait"
    );
    assert_eq!(std::fs::read(&auth_count).unwrap().len(), 1);

    // 2. Permanent auth, missing-binary, and version-skew exit 1 in non-TTY watch without leaking raw JSON.
    for (host, count_file, expected_count, forbidden) in [
        ("auth-box", &auth_count, 2usize, None),
        ("auth-dot-box", &auth_dot_count, 1usize, None),
        ("missing-box", &missing_count, 1usize, None),
        ("skew-box", &skew_count, 1usize, Some("future_variant")),
    ] {
        let mut piped = env
            .cmd()
            .env("PATH", &mock_path)
            .args(["status", "-H", host, "-w", "0.2"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let status = wait_child_bounded(
            &mut piped,
            Duration::from_secs(5),
            "non-TTY watch on fatal error",
        );
        assert_eq!(status.code(), Some(1));
        let mut out = String::new();
        std::io::Read::read_to_string(&mut piped.stdout.take().unwrap(), &mut out).unwrap();
        assert!(out.contains("stopped retrying"), "{host} stdout={out}");
        if let Some(secret) = forbidden {
            assert!(!out.contains(secret), "{host} leaked raw JSON: {out}");
        }
        assert_eq!(std::fs::read(count_file).unwrap().len(), expected_count);
    }

    // 3. Non-TTY watch flushes the final fatal error frame if the sole worker stops mid-interval.
    let mut revoke_piped = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["status", "-H", "revoke-box", "-w", "0.2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let revoke_status = wait_child_bounded(
        &mut revoke_piped,
        Duration::from_secs(8),
        "non-TTY watch mid-interval fatal flush",
    );
    assert_eq!(revoke_status.code(), Some(1));
    let mut revoke_out = String::new();
    std::io::Read::read_to_string(&mut revoke_piped.stdout.take().unwrap(), &mut revoke_out)
        .unwrap();
    assert!(
        revoke_out.contains("not running") && revoke_out.contains("stopped retrying"),
        "expected both initial Ready frame and final fatal error frame:\n{revoke_out}"
    );
}

#[test]
fn watch_legacy_clamp_and_wedged_local_quit() {
    let env = TestEnv::new("watch-legacy");
    let remote_state = TestEnv::new("watch-legacy-r");
    let bin_root = ExecDir::new("mock-legacy-ssh");
    let legacy_count = env.dir.join("legacy-count");

    let mock_path = write_mock_ssh(
        &bin_root.0,
        &remote_state,
        &format!(
            r#"# Emulates an older v0.1.0 single-shot remote (ignores --persistent).
printf 'x' >> '{legacy_count}'
legacy_cmd=$(printf '%s' "$remote_cmd" | sed "s/ '--persistent'$//")
head -n 1 | /bin/sh -c "exec $legacy_cmd"
exit $?"#,
            legacy_count = legacy_count.display(),
        ),
    );
    let cfg_json = serde_json::json!({
        "hosts": {
            "legacy-box": { "ssh_target": "legacy-host", "ration_bin": env.bin.display().to_string() },
        }
    });
    std::fs::write(
        env.dir.join("config.json"),
        serde_json::to_vec(&cfg_json).unwrap(),
    )
    .unwrap();

    // 1. Legacy single-shot remote is detected on reply #1 and clamped well past 1s (min 15s).
    let legacy_script = format!(
        "stty rows 24 cols 100; '{}' status -H legacy-box -w 0.2; echo code=$?",
        env.bin.display()
    );
    let (mut legacy_child, mut legacy_pty) = Pty::spawn(
        env.cmd_for("/bin/sh")
            .env("PATH", &mock_path)
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .args(["-c", &legacy_script]),
    );
    legacy_pty.expect("legacy-box");
    legacy_pty.expect("legacy SSH polling (min 15s; upgrade remote ration to reuse SSH)");
    thread::sleep(Duration::from_millis(1200));
    legacy_pty.send("q");
    legacy_pty.expect("code=0");
    assert!(legacy_child.wait().unwrap().success());
    assert_eq!(std::fs::read(&legacy_count).unwrap().len(), 1);

    // 2. Quitting watch (`q`) exits promptly even if the local daemon is SIGSTOP'd.
    struct ContGuard(libc::pid_t);
    impl Drop for ContGuard {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0, libc::SIGCONT) };
        }
    }
    assert!(env.run(&["-q", "--", "true"]).status.success());
    let snap: Value = serde_json::from_slice(&env.run(&["status", "--json"]).stdout).unwrap();
    let daemon_pid = snap["daemon_pid"].as_u64().unwrap() as libc::pid_t;
    assert!(daemon_pid > 0);
    unsafe { libc::kill(daemon_pid, libc::SIGSTOP) };
    let cont_guard = ContGuard(daemon_pid);
    let local_script = format!(
        "stty rows 24 cols 100; '{}' status -w 0.2; echo code=$?",
        env.bin.display()
    );
    let (mut local_child, mut local_pty) =
        Pty::spawn(env.cmd_for("/bin/sh").args(["-c", &local_script]));
    local_pty.expect("\x1b[?1049h");
    thread::sleep(Duration::from_millis(100));
    let quit_started = Instant::now();
    local_pty.send("q");
    local_pty.expect("\x1b[?1049l");
    local_pty.expect("code=0");
    assert!(
        quit_started.elapsed() < Duration::from_secs(5),
        "watch hung on q while local daemon was SIGSTOP'd"
    );
    drop(cont_guard);
    assert!(local_child.wait().unwrap().success());
}

#[test]
fn v020_remote_status_without_host_load_renders_cleanly_in_status_and_watch() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new("v020-remote");
    let remote_state = TestEnv::new("v020-remote-r");
    let bin_root = ExecDir::new("mock-v020-ssh");

    let fake_v020_bin = bin_root.0.join("ration-v020");
    let v020_script = r#"#!/bin/sh
V020_RESP='{"type":"status","version":"0.2.0","daemon_pid":4242,"hostname":"v020-host","home":"/home/alice","allow_submit":true,"paused":false,"uptime_secs":120,"idle_secs":600,"max_cpus":16,"used_cpus":0,"max_mem_mb":65536,"used_mem_mb":0,"cpu_pool":"0-15","exclusive_active":null,"shared_qos":"nice","hardware":{"os":"linux","arch":"x86_64","total_cpus":64,"numa_nodes":2,"total_mem_mb":262144},"running":[],"queued":[],"recent":[]}'
if [ "$1" = "_rpc" ] && [ "$2" = "--persistent" ]; then
    printf '\nration-rpc-v1\n'
    while IFS= read -r _line; do
        printf '%s\n' "$V020_RESP"
    done
    exit 0
fi
IFS= read -r _line
printf '\n%s\n' "$V020_RESP"
"#;
    std::fs::write(&fake_v020_bin, v020_script).unwrap();
    std::fs::set_permissions(&fake_v020_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mock_path = write_mock_ssh(
        &bin_root.0,
        &remote_state,
        r#"exec /bin/sh -c "exec $remote_cmd""#,
    );
    let cfg_json = serde_json::json!({
        "hosts": {
            "v020-box": {
                "ssh_target": "v020-host",
                "ration_bin": fake_v020_bin.display().to_string(),
            }
        }
    });
    std::fs::write(
        env.dir.join("config.json"),
        serde_json::to_vec(&cfg_json).unwrap(),
    )
    .unwrap();

    // 1. One-shot `ration status -H v020-box` renders a v0.2.0 snapshot without a load line.
    let status_out = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["status", "-H", "v020-box"])
        .output()
        .unwrap();
    assert!(
        status_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_text.contains("v020-box")
            && status_text.contains("idle")
            && status_text.contains("CPU 0/16")
            && status_text
                .contains("64 cores (2 NUMA nodes), 256G RAM, pool 0-15, v0.2.0, up 2m00s"),
        "unexpected v0.2.0 status output:\n{status_text}"
    );
    assert!(
        !status_text.contains("host load:") && !status_text.contains("container load:"),
        "v0.2.0 status without host_load must not emit a load line:\n{status_text}"
    );

    // 2. JSON output omits `host_load` for v0.2.0 remote snapshots.
    let json_out = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["status", "-H", "v020-box", "--json"])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let snap: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(snap["version"], "0.2.0");
    assert_eq!(snap["daemon_pid"], 4242);
    assert!(snap.get("host_load").is_none(), "snap={snap}");

    // 3. Non-TTY watch mode renders v0.2.0 remote frames without extra load lines.
    let mut piped = env
        .cmd()
        .env("PATH", &mock_path)
        .args(["status", "-H", "v020-box", "-w", "0.2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = piped.stdout.take().unwrap();
    let mut captured = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while captured.matches("v020-box").count() < 2 {
        assert!(
            Instant::now() < deadline,
            "v0.2.0 watch did not emit 2 frames; output={captured:?}"
        );
        let mut pfd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, 100) } > 0 {
            let mut buf = [0u8; 4096];
            let n = stdout.read(&mut buf).unwrap();
            assert!(n > 0, "v0.2.0 watch closed early; output={captured:?}");
            captured.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }
    drop(stdout);
    let status = wait_child_bounded(&mut piped, Duration::from_secs(5), "v0.2.0 watch exit");
    assert!(
        status.code() == Some(141) || status.success(),
        "unexpected v0.2.0 watch exit: {status:?}"
    );
    assert!(
        captured.contains("v0.2.0")
            && !captured.contains("host load:")
            && !captured.contains("container load:"),
        "v0.2.0 watch output unexpected:\n{captured}"
    );

    // 4. TTY watch mode also renders v0.2.0 and exits on `q`.
    let pty_script = format!(
        "stty rows 24 cols 100; '{}' status -H v020-box -w 0.2; echo code=$?",
        env.bin.display()
    );
    let (mut child, mut pty) = Pty::spawn(
        env.cmd_for("/bin/sh")
            .env("PATH", &mock_path)
            .env("TERM", "xterm-256color")
            .args(["-c", &pty_script]),
    );
    pty.expect("v020-box");
    pty.expect("v0.2.0");
    pty.send("q");
    pty.expect("code=0");
    assert!(child.wait().unwrap().success());
}
