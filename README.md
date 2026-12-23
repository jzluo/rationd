# rationd

`rationd` is a lightweight job queue for local machines and remote SSH hosts, installed as the `ration` CLI. It schedules jobs within CPU and memory budgets and coordinates named locks so that parallel work doesn't overload your machines.

## Install

Requires macOS or Linux.

```bash
# Prebuilt binary via shell installer (installs to ~/.local/bin)
curl -fsSL https://github.com/jzluo/rationd/releases/latest/download/rationd-installer.sh | sh

# Homebrew (macOS / Linux)
brew install jzluo/tap/ration

# Cargo (prebuilt via cargo-binstall, or build from source)
cargo binstall rationd
cargo install rationd
```

Prebuilt binaries for macOS (`arm64`, `x86_64`) and static Linux (`x86_64`, `aarch64`) are also available on the [Releases](https://github.com/jzluo/rationd/releases) page. For managing jobs on remote hosts, install `ration` on the remote hosts as well.

## Usage

```bash
# Queue a job using the full CPU budget at lower OS priority
ration -- cargo test

# Reserve 4 CPUs and 8 GB of memory. Waits in the queue if the budget is full
ration -c 4 --mem 8G -- pytest -n 4

# Exit if queued longer than 5 minutes, or cancel if runtime exceeds 1 hour
ration --max-wait 5m --time-limit 1h -- cargo test

# Serialize access to a named resource like "gpu0"
ration -c 4 --lock gpu0 -- python3 train.py

# Wait for running jobs to finish, then run alone (e.g. for benchmarks)
ration --exclusive -- python3 bench.py
```

### Remote and background pipelines

Use `-H` to run commands on a remote SSH host. Jobs started with `submit` run in the daemon and survive SSH disconnects:

```bash
# Run a command on a remote SSH host
ration -H devbox -c 8 -- cargo test

# Submit background jobs and chain them with --after
BUILD=$(ration -H devbox submit --id-only -- cargo build --release)
BENCH=$(ration -H devbox submit --exclusive --after "$BUILD" --id-only -- python3 bench.py)
ration -H devbox follow "$BENCH"
```

Pass environment variables to local or remote jobs with `--env`. On remote hosts, values are sent via SSH stdin so that secrets aren't visible in process lists:

```bash
ration -H gpu-box submit --env CUDA_VISIBLE_DEVICES=1 -- python3 train.py
ration -H gpu-box submit --env WANDB_API_KEY -- python3 train.py   # Forward from local env
```

### Status and live control

```bash
ration status --all -w         # Watch all local and remote hosts
ration pause                   # Hold the queue. Running jobs keep going
ration resume                  # Resume the queue
ration budget -c 4 --mem 32G   # Set and save the CPU and memory budget 
ration budget --reset          # Reset the saved budget to host defaults
ration clean                   # Delete recent history and old submitted job logs
```

`ration status -w` keeps a single SSH connection open per remote host (with older remote `ration` binaries, it falls back to polling at most once every 15s).

Run `ration --help` or `ration <subcommand> --help` for all flags.

## How it works

- **One queue per host.** Shared jobs run in parallel if their CPU, memory, and lock requests fit within the budget; otherwise, they wait in the queue. Jobs that omit `-c` reserve the full CPU budget (`max_cpus`) unless `default_cpus` is set (pass `-c 0` to skip CPU reservation). `--exclusive` jobs wait for all active jobs to finish, hold back new jobs, and run alone at normal priority, warning if non-`ration` load is high (on stderr for foreground jobs, or in the job's stderr log for submitted jobs). `ration status` also reports live host or container CPU and memory usage alongside `ration`'s budget.
- **On-demand daemon.** No background service to install: the first job starts the daemon automatically (`ration status` stays read-only), and it exits after a 10-minute idle period. Jobs that crash or get `SIGKILL` still release their slots.
- **OS priority.** Shared jobs run at lower priority (`utility` QoS on macOS, `nice` 10 on Linux), while `--exclusive` jobs run at normal priority.
- **CPU limits.** On Linux, `-c N` (or `default_cpus`, or a lowered `max_cpus`) is a hard limit: the job can run on any core, but uses at most N CPUs' worth of time. `ration` runs the job in a systemd user scope with a `CPUQuota`, which needs cgroup v2, a systemd login session, and lingering (run `loginctl enable-linger` once). Without lingering, systemd would stop limited jobs soon after you log out, so `ration` leaves them unlimited. If the limit can't be applied, the job still runs with a warning giving the reason (on stderr, or in the job's stderr log for submitted jobs), which `ration status` also shows. On macOS, `-c` only sets the thread-count variables below. When the machine is full, limited jobs share the CPU equally with your SSH session instead of yielding to it, so set `max_cpus` below the total if you want your shell to stay fast. If a limited job runs out of memory, systemd stops the whole job rather than one process.
- **Job environment.** When a job is CPU-capped (via `-c`, `default_cpus`, a lowered `max_cpus` budget, or a subset `cpu_pool`), `ration` sets common thread-count variables (`CARGO_BUILD_JOBS`, `OMP_NUM_THREADS`, `RAYON_NUM_THREADS`, `GOMAXPROCS`, etc.). Full-host uncapped jobs leave those variables untouched. `ration` also exports `RATION_CPUS`, `RATION_MODE`, and `RATION_JOB_ID` (as well as `RATION_MEM_MB` and `RATION_CPU_LIST` when applicable) for tools that take CLI flags instead (e.g. `ration --shell 'pytest -n "$RATION_CPUS"'`).

## Cargo shim

Install the optional `cargo` shim to route `cargo build`, `test`, `check`, and `clippy` through `ration` automatically (and run `cargo bench` as `--exclusive`):

```bash
ration shim install cargo      # symlink ~/.local/bin/cargo to ration
ration shim status cargo
ration shim uninstall cargo
```

Put `~/.local/bin` before `~/.cargo/bin` in `$PATH`. Fast commands (`metadata`, `fmt`, `run`) skip scheduling. Set `RATION_BYPASS=1` to bypass the shim for one command or for tools like rust-analyzer.

## Configuration

Edit the config at `~/.config/rationd/config.json`. Every field is optional: by default `ration` uses all detected CPUs and memory, so lower `max_cpus` or `max_mem` (here or with `ration budget`) if you want to leave some headroom. Run `ration config` to inspect the active settings.

```json
{
  "max_cpus": 12,
  "max_mem": "48G",
  "shared_qos": "auto",
  "cpu_quota": true,
  "idle_secs": 600,
  "hosts": {
    "devbox": {
      "ssh_target": "devbox",
      "ration_bin": "ration",
      "ssh_args": ["-p", "2222"]
    }
  }
}
```

`shared_qos` accepts `"auto"` (default), `"background"`, or `"none"`. You can also set `"default_cpus": <n_cpus>` to change the CPU reservation for shared jobs that omit `-c` (defaults to `max_cpus`; set `0` to skip CPU reservation).

Set `"cpu_quota": false` to turn off hard CPU limits on a Linux host, or `RATION_CPU_QUOTA=0` to turn them off for one job. This also silences the warning on hosts where limits can't be applied, and avoids the small startup cost when running many short commands. A build server (`sccache`, `gradle`, `bazel`) started by a limited job shares that job's limit until the job ends, then keeps running at low priority without one.

On Linux, `cpu_pool` keeps all jobs on a fixed set of CPUs, such as `"cpu_pool": "0-63"` (or `RATION_CPU_POOL=0-63`; set it to `none` to override the config). It is unset by default, so the OS can move jobs to whichever cores are idle.

`-H` works with any SSH alias from `~/.ssh/config`; adding entries under `hosts` is only needed for `ration status --all` or custom `ration_bin` / `ssh_args`.

On macOS, runtime files (socket, lock, logs, and history) are stored in `~/.cache/rationd`. On Linux, the socket and lock are kept in `/tmp/rationd-<uid>/`, and logs and history in `~/.local/state/rationd/<hostname>`. Override these paths with `RATION_STATE_DIR` or `RATION_SOCKET`.

## Coding agents

Add this snippet to your `AGENTS.md` or `CLAUDE.md`:

```markdown
## Local and remote job coordination with `ration`
- Run heavy builds, tests, and compilers with `ration -- <cmd>` (pass `-c <n_cpus>` to run jobs in parallel, `--shell 'pytest -n "$RATION_CPUS"'` for explicit thread flags or compound commands, and `--exclusive` for benchmarks/profilers).
- For long jobs or pipelines, use `ration submit --id-only -- <cmd>` (chain with `--after <job_id>`), then `ration wait` or `ration logs`; reserve RAM with `--mem 16G` and shared resources with `--lock <name>`.
- For remote compute, use `ration -H <host>` instead of raw `ssh` (pass `--cwd <dir>` and keep the same `-H <host>` on `wait`/`logs`/`cancel`/`--after`), and check `ration status --all` before starting long jobs.
- Do not run `ration budget`, `pause`, `daemon stop`, or cancel jobs you didn't start unless asked — other sessions share the queue.
```

## Caveats

- **Budgets are cooperative.** `ration` only coordinates commands run through it. `--mem` gates whether a job can start without capping its runtime allocations. CPU limits are only enforced on Linux, where systemd allows it (see above). On systemd Linux, you can add a hard memory cap by wrapping the command in a user cgroup scope (include `-p CPUQuota=` too, since a nested scope runs outside `ration`'s quota): `ration -c 4 --mem 8G -- systemd-run --user --scope -p CPUQuota=400% -p MemoryMax=8G -p MemorySwapMax=0 -- <cmd>`.
- **Submitted jobs run outside caller sandboxes.** Foreground `ration -- <cmd>` stays in the caller's process tree, while `ration submit` spawns jobs from the daemon. For sandboxed agents, start the daemon in lease-only mode (`ration daemon --lease-only` or `"allow_submit": false` in config) so it refuses to spawn commands. Expose only the socket file to the sandbox, not the state directory holding `admin.token` (which authorizes control commands).
- **Daemons are per user.** Separate users on the same host don't share a queue. `ration status` reports live host or container load alongside your budget, and `--exclusive` warns if non-`ration` load is high. To cooperatively keep users on separate halves of a shared Linux box, split `max_cpus` / `max_mem` and assign each user a distinct `cpu_pool` aligned to socket or L3 cache boundaries, keeping SMT siblings together (check with `lscpu -e=CPU,CORE,SOCKET,CACHE`; note `cpu_pool` sets OS thread affinity rather than a kernel-locked cpuset).

## License

Apache-2.0
