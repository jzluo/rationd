mod cli;
mod daemon;
mod foreground;
mod managed;
mod remote;
mod scheduling;
mod shim;

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestEnv {
    dir: PathBuf,
    sock: PathBuf,
    bin: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rationd-test-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("rationd.sock");
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_ration"));
        Self { dir, sock, bin }
    }

    fn cmd(&self) -> Command {
        self.cmd_for(&self.bin)
    }

    fn cmd_for(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut c = Command::new(program);
        c.env("RATION_STATE_DIR", &self.dir)
            .env("RATION_SOCKET", &self.sock)
            .env("RATION_CONFIG", self.dir.join("config.json"))
            .env("RATION_MAX_CPUS", "4")
            .env_remove("RATION_DEFAULT_CPUS")
            .env("RATION_SHARED_QOS", "none")
            .env("RATION_IDLE_SECS", "10")
            .env_remove("RATION_CPU_POOL")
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
        c
    }
}

impl TestEnv {
    fn run(&self, args: &[&str]) -> std::process::Output {
        self.cmd().args(args).output().unwrap()
    }

    fn wait_stdout(&self, job_id: u64) -> String {
        let out = self.run(&["wait", &job_id.to_string(), "--timeout", "10"]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

/// Return the job ID printed by a successful `ration submit --json`.
fn job_id(out: &std::process::Output) -> u64 {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["job_id"]
        .as_u64()
        .unwrap()
}

struct ExecDir(PathBuf);

impl ExecDir {
    /// Directory suitable for executing generated scripts even when `/tmp` is mounted `noexec`.
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = option_env!("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("rationd-exec-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for ExecDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Pty {
    master: std::fs::File,
    seen: String,
}

impl Pty {
    /// Spawn `cmd` as the session leader of a new pseudo-terminal.
    fn spawn(cmd: &mut Command) -> (std::process::Child, Self) {
        Self::spawn_with_winsize(cmd, None)
    }

    /// Spawn `cmd` on a pseudo-terminal initialized with a non-zero window size.
    fn spawn_sized(cmd: &mut Command, rows: u16, cols: u16) -> (std::process::Child, Self) {
        Self::spawn_with_winsize(cmd, Some((rows, cols)))
    }

    fn spawn_with_winsize(
        cmd: &mut Command,
        size: Option<(u16, u16)>,
    ) -> (std::process::Child, Self) {
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt;

        let (mut master, mut slave) = (0, 0);
        let mut ws = size.map(|(ws_row, ws_col)| libc::winsize {
            ws_row,
            ws_col,
            ws_xpixel: 0,
            ws_ypixel: 0,
        });
        let winp = ws
            .as_mut()
            .map_or(std::ptr::null_mut(), |w| w as *mut libc::winsize);
        unsafe {
            let rc = libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                winp,
            );
            assert_eq!(rc, 0, "openpty failed");
            libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
            cmd.pre_exec(move || match libc::login_tty(slave) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            });
            let child = cmd.spawn().unwrap();
            libc::close(slave);
            let master = std::fs::File::from_raw_fd(master);
            (
                child,
                Self {
                    master,
                    seen: String::new(),
                },
            )
        }
    }

    fn send(&mut self, input: &str) {
        self.master.write_all(input.as_bytes()).unwrap();
    }

    /// Consume terminal output through the next occurrence of `needle`.
    fn expect(&mut self, needle: &str) {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pos) = self.seen.find(needle) {
                self.seen.drain(..pos + needle.len());
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no {needle:?} in terminal output {:?}",
                self.seen
            );
            let mut pfd = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pfd, 1, 100) } > 0 {
                let mut buf = [0u8; 4096];
                let n = self.master.read(&mut buf).unwrap_or(0);
                assert!(
                    n > 0,
                    "terminal closed before {needle:?}; output {:?}",
                    self.seen
                );
                self.seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = self
            .cmd()
            .args(["daemon", "stop", "--force"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// Kept at the crate root so `macos_shared_qos_preserves_dyld_env` can invoke
// `--exact dyld_env_helper` without coupling to a submodule path.
#[cfg(target_os = "macos")]
#[test]
fn dyld_env_helper() {
    if std::env::var_os("RATION_TEST_PRINT_DYLD").is_some() {
        println!(
            "DYLD_LIBRARY_PATH={}",
            std::env::var("DYLD_LIBRARY_PATH").unwrap_or_else(|_| "UNSET".to_string())
        );
    }
}
