#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("rationd currently supports macOS and Linux");

mod client;
mod config;
mod cpuset;
mod daemon;
mod protocol;
mod runner;
mod scheduler;
mod shim;
mod sys;

use crate::config::{EffectiveConfig, format_mem_mb, format_mem_mb_exact, parse_mem_mb};
use crate::protocol::{
    JobId, JobState, LogStream, MAX_WIRE_LINE_BYTES, Mode, Request, Response, RunOptions,
    StatusSnapshot, read_bounded_line,
};
use lexopt::Parser;
use lexopt::prelude::*;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();

    if shim::invoked_as_cargo_shim() {
        let code = shim::run_cargo_shim(&raw_args);
        return ExitCode::from(code.clamp(0, 255) as u8);
    }

    #[cfg(target_os = "macos")]
    if raw_args.first().and_then(|s| s.to_str()) == Some("_qos") {
        let code = sys::exec_with_qos(&raw_args[1..]);
        return ExitCode::from(code.clamp(0, 255) as u8);
    }

    let args: Vec<String> = raw_args
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    let code = run_cli(&args);
    ExitCode::from(code.clamp(0, 255) as u8)
}

// Exit quietly with 141 (128 + SIGPIPE) on EPIPE instead of panicking; SIGPIPE stays
// ignored process-wide so daemon-socket writes still observe EPIPE for retry.
fn write_stdout(args: std::fmt::Arguments<'_>, newline: bool) {
    let mut out = io::stdout().lock();
    let res = out
        .write_fmt(args)
        .and_then(|()| {
            if newline {
                out.write_all(b"\n")
            } else {
                Ok(())
            }
        })
        .and_then(|()| out.flush());
    if let Err(e) = res {
        if e.kind() == io::ErrorKind::BrokenPipe {
            std::process::exit(141);
        }
        eprintln!("[ration] error: stdout: {e}");
        std::process::exit(1);
    }
}

macro_rules! out_print {
    ($($arg:tt)*) => {
        write_stdout(format_args!($($arg)*), false)
    };
}

macro_rules! out_println {
    () => {
        write_stdout(format_args!(""), true)
    };
    ($($arg:tt)*) => {
        write_stdout(format_args!($($arg)*), true)
    };
}

enum CliErr {
    Help(&'static str),
    Usage(String),
    Runtime(String),
}

impl From<lexopt::Error> for CliErr {
    fn from(err: lexopt::Error) -> Self {
        Self::Usage(format_lexopt(err))
    }
}

fn format_lexopt(err: lexopt::Error) -> String {
    match err {
        lexopt::Error::UnexpectedOption(opt) => format!("unknown flag '{opt}'"),
        other => other.to_string(),
    }
}

fn local_only_err(sub: &str) -> CliErr {
    CliErr::Usage(format!(
        "'{sub}' is local-only and does not accept -H/--host"
    ))
}

fn run_cli(args: &[String]) -> i32 {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_global_help();
        return 0;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        out_println!("ration {} (rationd)", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if args[0] == "_remote-run" {
        return cmd_internal_remote_run(&EffectiveConfig::load());
    }
    if args[0] == "_rpc" {
        return cmd_internal_rpc(&EffectiveConfig::load());
    }

    match dispatch_cli(args) {
        Ok(code) => code,
        Err(CliErr::Help(text)) => {
            out_println!("{text}");
            0
        }
        Err(CliErr::Usage(msg)) => {
            eprintln!("[ration] error: {msg}");
            2
        }
        Err(CliErr::Runtime(msg)) => {
            eprintln!("[ration] error: {msg}");
            1
        }
    }
}

const HOST_SUBCMDS: &[&str] = &[
    "run", "submit", "wait", "logs", "follow", "cancel", "status", "pause", "resume", "budget",
    "clean",
];
const LOCAL_ONLY_SUBCMDS: &[&str] = &["config", "daemon", "shim"];

fn dispatch_cli(args: &[String]) -> Result<i32, CliErr> {
    let orig_args_len = args.len();
    let dashdash_idx = args.iter().position(|a| a == "--");
    let first = args[0].as_str();
    let (subcmd, parser, host, implicit_run) = if first.starts_with("-H")
        || first == "--host"
        || first.starts_with("--host=")
    {
        let mut parser = Parser::from_args(args);
        let _ = parser.next()?;
        let host = parse_host(parser.value()?)?;
        let next_sub = parser
            .raw_args()?
            .peek()
            .and_then(|s| s.to_str())
            .map(str::to_owned);
        match next_sub.as_deref() {
            Some(sub) if LOCAL_ONLY_SUBCMDS.contains(&sub) => return Err(local_only_err(sub)),
            Some(sub) if HOST_SUBCMDS.contains(&sub) => {
                let _ = parser.raw_args()?.next();
                (sub.to_string(), parser, Some(host), false)
            }
            Some(other) if !other.starts_with('-') => {
                return Err(CliErr::Usage(format!(
                    "unknown subcommand '{other}' (to run a command: ration -H {host} -- {other} ...)"
                )));
            }
            _ => ("run".to_string(), parser, Some(host), true),
        }
    } else if first.starts_with('-') {
        ("run".to_string(), Parser::from_args(args), None, true)
    } else if HOST_SUBCMDS.contains(&first) || LOCAL_ONLY_SUBCMDS.contains(&first) {
        (
            first.to_string(),
            Parser::from_args(&args[1..]),
            None,
            false,
        )
    } else {
        return Err(CliErr::Usage(format!(
            "unknown subcommand '{first}' (to run a command: ration -- {first} ...)"
        )));
    };

    match subcmd.as_str() {
        "run" => cmd_run(parser, host, implicit_run, orig_args_len, dashdash_idx),
        "submit" => cmd_submit(parser, host),
        "wait" => cmd_wait(parser, host),
        "logs" => cmd_logs(parser, host, false),
        "follow" => cmd_logs(parser, host, true),
        "cancel" => cmd_cancel(parser, host),
        "status" => cmd_status(parser, host),
        "pause" => cmd_simple_host_op(
            parser,
            host,
            Request::Pause { admin_token: None },
            HELP_PAUSE,
        ),
        "resume" => cmd_simple_host_op(
            parser,
            host,
            Request::Resume { admin_token: None },
            HELP_RESUME,
        ),
        "budget" => cmd_budget(parser, host),
        "clean" => cmd_simple_host_op(
            parser,
            host,
            Request::Clean { admin_token: None },
            HELP_CLEAN,
        ),
        "config" => cmd_config(parser),
        "daemon" => cmd_daemon(parser),
        "shim" => cmd_shim(parser),
        _ => unreachable!(),
    }
}

macro_rules! exec_options_help {
    () => {
        "  -c, --cpus <N>             Reserve N CPUs and cap thread counts (default: max_cpus; 0 for unrationed)
  -x, --exclusive            Wait for active jobs to finish, then run alone at normal priority
  -m, --mem <SIZE>           Memory reservation (e.g. 512M, 8G, 16GiB)
  -H, --host <NAME>          Target host (local or SSH alias)
  -e, --env <KEY[=VALUE]>    Set an environment variable (KEY alone forwards its current value)
      --lock <NAME,...>      Acquire named exclusive lock(s) (e.g. gpu0, db)
      --after <ID,...>       Run only after listed job ID(s) succeed
      --after-any <ID,...>   Run after listed job ID(s) finish (even on failure)
      --cwd <DIR>            Working directory (remote hosts default to $HOME)
      --label <TEXT>         Label shown in `ration status`
      --priority <INT>       Queue priority (higher starts sooner; default: 0)
      --time-limit <DUR>     Cancel if runtime exceeds DUR (e.g. 300, 15m, 1h30m)
      --shell <SCRIPT>       Run a shell script via bash -c
      --no-env-caps          Do not inject CARGO_BUILD_JOBS / OMP_NUM_THREADS / etc."
    };
}

const HELP_RUN: &str = concat!(
    "USAGE:\n  ration [run] [OPTIONS] [-- <COMMAND...> | --shell <SCRIPT>]\n\nRun a command in the foreground through rationd.\n\nOPTIONS:\n",
    exec_options_help!(),
    "\n      --max-wait <DUR>       Give up and exit 124 if still queued after DUR (e.g. 60, 5m; default: RATION_MAX_WAIT)\n",
    "  -q, --quiet                Suppress status messages on stderr\n",
    "  -h, --help                 Show this help"
);

const HELP_SUBMIT: &str = concat!(
    "USAGE:\n  ration submit [OPTIONS] [--json | --id-only] [-- <COMMAND...> | --shell <SCRIPT>]\n\nSubmit a background job to the daemon (survives disconnects).\n\nOPTIONS:\n",
    exec_options_help!(),
    "\n      --json                 Output submitted job details as JSON\n",
    "      --id-only              Output only the submitted job ID (for scripts)\n",
    "  -h, --help                 Show this help"
);

struct ParsedExecFlags {
    host: Option<String>,
    mode: Mode,
    priority: i32,
    label: String,
    cwd: Option<String>,
    shell: Option<String>,
    env_caps: bool,
    mem_mb: u64,
    locks: Vec<String>,
    after: Vec<JobId>,
    after_any: Vec<JobId>,
    time_limit_secs: Option<u64>,
    max_wait_secs: Option<u64>,
    quiet: bool,
    json: bool,
    id_only: bool,
    set_env: BTreeMap<String, String>,
    argv: Vec<String>,
}

fn parse_exec_flags(
    mut parser: Parser,
    mut host: Option<String>,
    is_submit: bool,
    implicit_run: bool,
    orig_args_len: usize,
    dashdash_idx: Option<usize>,
) -> Result<ParsedExecFlags, CliErr> {
    let help = if is_submit { HELP_SUBMIT } else { HELP_RUN };
    let mut exclusive = false;
    let mut cpus: Option<u32> = None;
    let mut priority: i32 = 0;
    let mut label = String::new();
    let mut cwd: Option<String> = None;
    let mut shell: Option<String> = None;
    let mut env_caps = true;
    let mut mem_mb: u64 = 0;
    let mut locks: Vec<String> = Vec::new();
    let mut after: Vec<JobId> = Vec::new();
    let mut after_any: Vec<JobId> = Vec::new();
    let mut time_limit_secs: Option<u64> = None;
    let mut max_wait_secs: Option<u64> = None;
    let mut quiet = false;
    let mut json = false;
    let mut id_only = false;
    let mut set_env = BTreeMap::new();
    let mut argv: Vec<String> = Vec::new();

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(help)),
            Short('x') | Long("exclusive") => exclusive = true,
            Short('c') | Long("cpus") => cpus = Some(parse_u32(parser.value()?, "--cpus")?),
            Short('m') | Long("mem") => {
                mem_mb = parse_mem_mb(&parser.value()?.string()?).map_err(CliErr::Usage)?;
            }
            Long("lock") => {
                let val = parser.value()?.string()?;
                for part in val.split(',').map(str::trim) {
                    if part.is_empty() {
                        return Err(CliErr::Usage(format!("empty lock name in --lock '{val}'")));
                    }
                    locks.push(part.to_string());
                }
            }
            Long("after") => parse_job_id_list(&parser.value()?.string()?, &mut after)?,
            Long("after-any") => parse_job_id_list(&parser.value()?.string()?, &mut after_any)?,
            Short('H') | Long("host") => host = Some(parse_host(parser.value()?)?),
            Long("cwd") => cwd = Some(parser.value()?.string()?),
            Long("label") => label = parser.value()?.string()?,
            Long("priority") => {
                let val = parser.value()?.string()?;
                priority = val
                    .parse()
                    .map_err(|_| CliErr::Usage(format!("invalid --priority value '{val}'")))?;
            }
            Long("time-limit") => {
                time_limit_secs = Some(parse_duration_flag(parser.value()?, "--time-limit", true)?);
            }
            Long("shell") => shell = Some(parser.value()?.string()?),
            Long("no-env-caps") => env_caps = false,
            Short('e') | Long("env") => {
                let val = parser.value()?.string()?;
                let (key, value) = match val.split_once('=') {
                    Some((k, v)) => (k.to_string(), v.to_string()),
                    None if !val.is_empty() => match std::env::var(&val) {
                        Ok(v) => (val, v),
                        Err(_) => {
                            return Err(CliErr::Usage(format!("--env {val}: variable is not set")));
                        }
                    },
                    None => (String::new(), String::new()),
                };
                if key.is_empty() {
                    return Err(CliErr::Usage("--env requires KEY=VALUE or KEY".into()));
                }
                set_env.insert(key, value);
            }
            Long("max-wait") => {
                if is_submit {
                    return Err(CliErr::Usage(
                        "--max-wait is only supported by 'run', not 'submit' (use `ration wait -t <dur>` to cap wait time; it stops waiting without cancelling the job)"
                            .into(),
                    ));
                }
                max_wait_secs = Some(parse_duration_flag(parser.value()?, "--max-wait", false)?);
            }
            Short('q') | Long("quiet") => {
                if is_submit {
                    return Err(CliErr::Usage(
                        "-q/--quiet is only supported by 'run', not 'submit' (use --id-only to print only the job ID)"
                            .into(),
                    ));
                }
                quiet = true;
            }
            Long("json") => {
                if !is_submit {
                    return Err(CliErr::Usage(
                        "--json is only supported by 'submit', not 'run'".into(),
                    ));
                }
                json = true;
            }
            Long("id-only") => {
                if !is_submit {
                    return Err(CliErr::Usage(
                        "--id-only is only supported by 'submit', not 'run'".into(),
                    ));
                }
                id_only = true;
            }
            Value(first) => {
                let first_str = first.string()?;
                let mut rest = Vec::new();
                for raw in parser.raw_args()? {
                    rest.push(raw.string()?);
                }
                if implicit_run
                    && (HOST_SUBCMDS.contains(&first_str.as_str())
                        || LOCAL_ONLY_SUBCMDS.contains(&first_str.as_str()))
                {
                    let first_idx = orig_args_len.saturating_sub(rest.len() + 1);
                    let after_dashdash = dashdash_idx.is_some_and(|dd| first_idx > dd);
                    if !after_dashdash {
                        return Err(CliErr::Usage(format!(
                            "options must come after subcommand '{first_str}' (use `ration {first_str} ...`, or put `--` before a command named '{first_str}')"
                        )));
                    }
                }
                argv.push(first_str);
                argv.extend(rest);
                break;
            }
            other => {
                return Err(CliErr::Usage(format!(
                    "{} (use `--` before command flags)",
                    format_lexopt(other.unexpected())
                )));
            }
        }
    }

    if json && id_only {
        return Err(CliErr::Usage(
            "--json cannot be combined with --id-only".into(),
        ));
    }
    if shell.is_some() && !argv.is_empty() {
        return Err(CliErr::Usage(
            "--shell cannot be combined with a positional command".into(),
        ));
    }
    if argv.is_empty() && shell.is_none() {
        return Err(CliErr::Usage(
            "missing command (usage: ration [-c N] [--exclusive] -- <command...>)".into(),
        ));
    }

    if exclusive && cpus == Some(0) {
        return Err(CliErr::Usage(
            "--cpus 0 cannot be combined with --exclusive".into(),
        ));
    }
    validate_exec_command(&argv, shell.as_deref())?;

    let mode = if exclusive {
        Mode::Exclusive { cpus }
    } else {
        Mode::Shared { cpus }
    };

    Ok(ParsedExecFlags {
        host,
        mode,
        priority,
        label,
        cwd,
        shell,
        env_caps,
        mem_mb,
        locks,
        after,
        after_any,
        time_limit_secs,
        max_wait_secs,
        quiet,
        json,
        id_only,
        set_env,
        argv,
    })
}

fn split_env_assignment(token: &str) -> Option<(&str, &str)> {
    let (key, val) = token.split_once('=')?;
    let mut chars = key.chars();
    let valid_key = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid_key.then_some((key, val))
}

fn validate_exec_command(argv: &[String], shell: Option<&str>) -> Result<(), CliErr> {
    if shell.is_some() {
        return Ok(());
    }
    let Some(first) = argv.first().map(String::as_str) else {
        return Ok(());
    };
    match first {
        "cd" => {
            return Err(CliErr::Usage(
                "'cd' is a shell builtin and cannot change directory for later commands (use --cwd <dir> or --shell '<script>')"
                    .into(),
            ));
        }
        "export" => {
            return Err(CliErr::Usage(
                "'export' is a shell builtin (use -e/--env KEY=VALUE or --shell '<script>')".into(),
            ));
        }
        "unset" | "source" | "." | "alias" | "unalias" | "eval" | "exec" => {
            return Err(CliErr::Usage(format!(
                "'{first}' is a shell builtin (use --shell '<script>')"
            )));
        }
        "--shell" | "--cwd" | "--exclusive" | "--mem" | "--lock" | "--after" | "--after-any"
        | "--time-limit" | "--max-wait" => {
            return Err(CliErr::Usage(format!(
                "'{first}' is a ration option and must come before '--'"
            )));
        }
        _ => {}
    }
    if let Some((key, val)) = split_env_assignment(first) {
        if argv.len() == 1 || runner::shell_snippet_hint(val).is_some() {
            return Err(CliErr::Usage(format!(
                "'{key}=...' looks like a shell command with an environment assignment (use --shell '<script>' or -e {key}=<value> -- <cmd>)"
            )));
        }
        return Err(CliErr::Usage(format!(
            "'{key}=...' looks like an environment assignment, not a command (use -e {key}=<value>, -e {key} to forward an existing variable, or --shell '<script>')"
        )));
    }
    Ok(())
}

fn annotate_local_not_found(cfg: &EffectiveConfig, host: Option<&str>, message: String) -> String {
    if client::is_local_host(host)
        && (message.starts_with("job #") || message.starts_with("dependency #"))
        && message.contains("not found")
    {
        if let Some(remote_host) = config::env_non_empty("RATION_REMOTE_HOST") {
            return format!("{message} on {remote_host}");
        }
        let remotes: Vec<&str> = cfg
            .hosts
            .keys()
            .map(String::as_str)
            .filter(|&h| h != "local")
            .collect();
        if remotes.is_empty() {
            format!("{message} on local (for a remote job, pass -H <host>)")
        } else {
            format!(
                "{message} on local (for a remote job, pass -H <host>; configured: {})",
                remotes.join(", ")
            )
        }
    } else {
        message
    }
}

fn parse_host(val: OsString) -> Result<String, CliErr> {
    let s = val.string()?;
    if s.trim().is_empty() {
        return Err(CliErr::Usage("--host value cannot be empty".into()));
    }
    Ok(s)
}

fn parse_u32(val: OsString, name: &str) -> Result<u32, CliErr> {
    let s = val.string()?;
    s.parse::<u32>()
        .map_err(|_| CliErr::Usage(format!("invalid {name} value '{s}'")))
}

fn parse_pos_u32(val: OsString, name: &str) -> Result<u32, CliErr> {
    let s = val.string()?;
    match s.parse::<u32>() {
        Ok(n) if n > 0 => Ok(n),
        Ok(_) => Err(CliErr::Usage(format!("{name} must be >= 1"))),
        Err(_) => Err(CliErr::Usage(format!("invalid {name} value '{s}'"))),
    }
}

fn parse_duration_flag(val: OsString, name: &str, require_positive: bool) -> Result<u64, CliErr> {
    let s = val.string()?;
    let secs = config::parse_duration_secs(&s)
        .map_err(|e| CliErr::Usage(format!("invalid {name} value '{s}': {e}")))?;
    if require_positive && secs == 0 {
        return Err(CliErr::Usage(format!("{name} must be > 0")));
    }
    Ok(secs)
}

fn parse_job_id(val: OsString) -> Result<JobId, CliErr> {
    let s = val.string()?;
    s.parse::<JobId>()
        .map_err(|_| CliErr::Usage(format!("invalid job id '{s}'")))
}

fn parse_job_id_list(spec: &str, out: &mut Vec<JobId>) -> Result<(), CliErr> {
    let mut count = 0;
    for part in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let id: JobId = part
            .parse()
            .map_err(|_| CliErr::Usage(format!("invalid job id '{part}' in '{spec}'")))?;
        out.push(id);
        count += 1;
    }
    if count == 0 {
        return Err(CliErr::Usage(format!("empty job id list '{spec}'")));
    }
    Ok(())
}

fn cmd_run(
    parser: Parser,
    host: Option<String>,
    implicit_run: bool,
    orig_args_len: usize,
    dashdash_idx: Option<usize>,
) -> Result<i32, CliErr> {
    let parsed = parse_exec_flags(
        parser,
        host,
        false,
        implicit_run,
        orig_args_len,
        dashdash_idx,
    )?;
    let cfg = EffectiveConfig::load();

    let opts = RunOptions {
        mode: parsed.mode,
        priority: parsed.priority,
        label: parsed.label,
        cwd: parsed.cwd,
        argv: parsed.argv,
        shell: parsed.shell,
        env_caps: parsed.env_caps,
        mem_mb: parsed.mem_mb,
        locks: parsed.locks,
        after: parsed.after,
        after_any: parsed.after_any,
        time_limit_secs: parsed.time_limit_secs,
        max_wait_secs: parsed
            .max_wait_secs
            .or_else(|| config::env_duration_secs("RATION_MAX_WAIT")),
        quiet: parsed.quiet,
        set_env: parsed.set_env,
    };

    let result = match parsed.host.as_deref() {
        h if client::is_local_host(h) => client::run_local_foreground(&cfg, &opts),
        Some(h) => client::run_remote_foreground(&cfg, h, &opts),
        None => unreachable!(),
    };

    result
        .map_err(|msg| CliErr::Runtime(annotate_local_not_found(&cfg, parsed.host.as_deref(), msg)))
}

fn cmd_submit(parser: Parser, host: Option<String>) -> Result<i32, CliErr> {
    let parsed = parse_exec_flags(parser, host, true, false, 0, None)?;
    let cfg = EffectiveConfig::load();

    let is_local = client::is_local_host(parsed.host.as_deref());
    let cwd = if is_local {
        runner::resolve_submit_cwd(parsed.cwd.as_deref()).map_err(CliErr::Runtime)?
    } else {
        parsed.cwd.unwrap_or_default()
    };

    let req = Request::Submit {
        mode: parsed.mode,
        priority: parsed.priority,
        label: parsed.label,
        cwd,
        argv: parsed.argv,
        shell: parsed.shell,
        env_caps: parsed.env_caps,
        mem_mb: parsed.mem_mb,
        locks: parsed.locks,
        after: parsed.after,
        after_any: parsed.after_any,
        time_limit_secs: parsed.time_limit_secs,
        env: is_local.then(runner::collect_process_env),
        set_env: parsed.set_env,
    };

    match client::send_to_host(&cfg, parsed.host.as_deref(), &req).map_err(CliErr::Runtime)? {
        Response::Submitted {
            job_id,
            state,
            position,
        } => {
            if parsed.id_only {
                out_println!("{job_id}");
            } else if parsed.json {
                let out = serde_json::json!({
                    "host": parsed.host.as_deref().unwrap_or("local"),
                    "job_id": job_id,
                    "state": state,
                    "position": position
                });
                out_println!("{}", serde_json::to_string_pretty(&out).unwrap());
            } else {
                let host_tag = parsed
                    .host
                    .as_deref()
                    .filter(|&h| h != "local")
                    .map(|h| format!(" on {h}"))
                    .unwrap_or_default();
                let pos_tag = position
                    .map(|p| format!(" (queue pos {p})"))
                    .unwrap_or_default();
                out_println!("submitted job #{job_id}{host_tag}: {state:?}{pos_tag}");
            }
            Ok(0)
        }
        Response::Error { message } => Err(CliErr::Runtime(annotate_local_not_found(
            &cfg,
            parsed.host.as_deref(),
            message,
        ))),
        other => Err(CliErr::Runtime(format!("unexpected response: {other:?}"))),
    }
}

const HELP_WAIT: &str = "\
USAGE:
  ration wait <JOB_ID>... [-H HOST] [-t|--timeout DUR] [--json]

Wait for submitted job(s) to finish and print up to the last 200 lines / 64 KiB
per stream (use `ration logs <JOB_ID> --full` for complete output).

OPTIONS:
  -H, --host <NAME>        Target host (local or SSH alias)
  -t, --timeout <DUR>      Max time to wait (e.g. 30, 5m, 1h; exits 124 on timeout)
      --json               Output wait result as JSON
  -h, --help               Show this help";

fn cmd_wait(mut parser: Parser, mut host: Option<String>) -> Result<i32, CliErr> {
    let mut timeout_secs: Option<u64> = None;
    let mut json = false;
    let mut job_ids: Vec<JobId> = Vec::new();

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(HELP_WAIT)),
            Short('H') | Long("host") => host = Some(parse_host(parser.value()?)?),
            Short('t') | Long("timeout") => {
                timeout_secs = Some(parse_duration_flag(parser.value()?, "--timeout", false)?);
            }
            Long("json") => json = true,
            Value(v) => job_ids.push(parse_job_id(v)?),
            other => return Err(other.unexpected().into()),
        }
    }

    if job_ids.is_empty() {
        return Err(CliErr::Usage(
            "missing job id (usage: ration wait <JOB_ID>... [-H HOST] [-t|--timeout DUR] [--json])"
                .into(),
        ));
    }

    let cfg = EffectiveConfig::load();
    let multi = job_ids.len() > 1;
    let waiter = if client::is_local_host(host.as_deref()) {
        client::current_outer_job_id()
    } else {
        None
    };
    let host_label = host.as_deref().unwrap_or("local");
    let deadline = timeout_secs.and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
    let mut json_results = Vec::new();
    let mut timed_out = false;
    let mut first_failure: Option<i32> = None;

    for job_id in job_ids {
        // One deadline covers every job: each request gets the time left, rounded up to a
        // whole second, and 0 once it has passed so the daemon reports the state at once.
        let req = Request::Wait {
            job_id,
            timeout_secs: deadline.map(|dl| {
                dl.saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    .ceil() as u64
            }),
            waiter,
            admin_token: None,
        };
        let result = match client::send_to_host(&cfg, host.as_deref(), &req) {
            Ok(Response::WaitResult {
                finished,
                job,
                stdout_tail,
                stderr_tail,
            }) => Ok((finished, job, stdout_tail, stderr_tail)),
            Ok(Response::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected response: {other:?}")),
            Err(e) => Err(e),
        };
        let (finished, job, stdout_tail, stderr_tail) = match result {
            Ok(r) => r,
            Err(message) => {
                let annotated = annotate_local_not_found(&cfg, host.as_deref(), message.clone());
                eprintln!("[ration] error: {annotated}");
                if json && multi {
                    json_results.push(serde_json::json!({
                        "host": host_label,
                        "job_id": job_id,
                        "error": message
                    }));
                }
                first_failure.get_or_insert(1);
                continue;
            }
        };

        if json {
            json_results.push(serde_json::json!({
                "host": host_label,
                "job_id": job_id,
                "finished": finished,
                "job": job,
                "stdout_tail": stdout_tail,
                "stderr_tail": stderr_tail
            }));
        } else {
            if multi {
                let status = job
                    .exit_code
                    .map(|c| format!("exit {c}"))
                    .unwrap_or_else(|| job.state.as_str().to_string());
                out_println!("== job #{job_id}: {status} ==");
            }
            if !stdout_tail.is_empty() {
                out_print!("{stdout_tail}");
                // Keep the next job's header on its own line.
                if multi && !stdout_tail.ends_with('\n') {
                    out_println!();
                }
            }
            if !stderr_tail.is_empty() {
                eprint!("{stderr_tail}");
            }
            if !finished {
                eprintln!(
                    "[ration] timed out waiting for job #{job_id} (still {})",
                    job.state.as_str()
                );
            } else if job.state == JobState::Cancelled {
                match &job.cancel_reason {
                    Some(reason) => eprintln!("[ration] job #{job_id} cancelled: {reason}"),
                    None => eprintln!("[ration] job #{job_id} cancelled"),
                }
            }
        }

        if !finished {
            timed_out = true;
        } else {
            let code = job.state.terminal_exit_code(job.exit_code);
            if code != 0 {
                first_failure.get_or_insert(code);
            }
        }
    }

    if json {
        if multi {
            out_println!("{}", serde_json::to_string_pretty(&json_results).unwrap());
        } else if let Some(out) = json_results.first() {
            out_println!("{}", serde_json::to_string_pretty(out).unwrap());
        }
    }

    Ok(if timed_out {
        124
    } else {
        first_failure.unwrap_or(0)
    })
}

const HELP_LOGS: &str = "\
USAGE:
  ration logs <JOB_ID> [-f|--follow] [-H HOST] [-n|--tail N | --full] [--stdout|--stderr] [--json]

Print captured logs for a submitted job (up to the last 256 KiB per stream by
default; pass --full for complete, untruncated output).

OPTIONS:
  -f, --follow             Stream logs live until the job finishes (conflicts with --json, --full)
  -H, --host <NAME>        Target host (local or SSH alias)
  -n, --tail <N>           Show only the last N lines (conflicts with --full)
      --full               Fetch the complete log without the 256 KiB cap or truncation marker
      --stdout             Show stdout only
      --stderr             Show stderr only
      --json               Output logs as JSON
  -h, --help               Show this help";

const HELP_FOLLOW: &str = "\
USAGE:
  ration follow <JOB_ID> [-H HOST] [-n|--tail N] [--stdout|--stderr]

Stream logs live for a submitted job until it finishes (shorthand for `ration logs -f`).

OPTIONS:
  -H, --host <NAME>        Target host (local or SSH alias)
  -n, --tail <N>           Start from the last N lines
      --stdout             Stream stdout only
      --stderr             Stream stderr only
  -h, --help               Show this help";

fn fetch_full_log_stream(
    cfg: &EffectiveConfig,
    host: Option<&str>,
    job_id: JobId,
    stream: LogStream,
    mut on_chunk: impl FnMut(&str),
) -> Result<(), CliErr> {
    const CHUNK_BYTES: usize = 262_144;
    let mut offset: u64 = 0;
    loop {
        let req = Request::Logs {
            job_id,
            stream,
            tail_lines: None,
            max_bytes: Some(CHUNK_BYTES),
            offset_bytes: Some(offset),
            admin_token: None,
        };
        match client::send_to_host(cfg, host, &req).map_err(CliErr::Runtime)? {
            Response::LogsResult {
                stdout,
                stderr,
                stdout_total_bytes,
                stderr_total_bytes,
                ..
            } => {
                let (chunk, total) = match stream {
                    LogStream::Stderr => (stderr, stderr_total_bytes.unwrap_or(0)),
                    LogStream::Stdout | LogStream::Both => {
                        (stdout, stdout_total_bytes.unwrap_or(0))
                    }
                };
                if !chunk.is_empty() {
                    on_chunk(&chunk);
                    offset = offset.saturating_add(chunk.len() as u64);
                }
                if chunk.is_empty() || offset >= total {
                    return Ok(());
                }
            }
            Response::Error { message } => {
                return Err(CliErr::Runtime(annotate_local_not_found(
                    cfg, host, message,
                )));
            }
            other => return Err(CliErr::Runtime(format!("unexpected response: {other:?}"))),
        }
    }
}

fn cmd_logs(
    mut parser: Parser,
    mut host: Option<String>,
    default_follow: bool,
) -> Result<i32, CliErr> {
    let help = if default_follow {
        HELP_FOLLOW
    } else {
        HELP_LOGS
    };
    let mut want_stdout = false;
    let mut want_stderr = false;
    let mut tail_lines: Option<usize> = None;
    let mut follow = default_follow;
    let mut full = false;
    let mut json = false;
    let mut job_id: Option<JobId> = None;

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(help)),
            Short('H') | Long("host") => host = Some(parse_host(parser.value()?)?),
            Short('f') | Long("follow") if !default_follow => follow = true,
            Long("full") => full = true,
            Short('n') | Long("tail") => {
                let v = parser.value()?.string()?;
                tail_lines = Some(
                    v.parse::<usize>()
                        .map_err(|_| CliErr::Usage(format!("invalid --tail value '{v}'")))?,
                );
            }
            Long("stdout") => want_stdout = true,
            Long("stderr") => want_stderr = true,
            Long("json") => json = true,
            Value(v) => {
                if job_id.is_some() {
                    let s = v.string()?;
                    return Err(CliErr::Usage(format!(
                        "unexpected argument '{s}' (only one job id is allowed)"
                    )));
                }
                job_id = Some(parse_job_id(v)?);
            }
            other => return Err(other.unexpected().into()),
        }
    }

    let stream = match (want_stdout, want_stderr) {
        (true, false) => LogStream::Stdout,
        (false, true) => LogStream::Stderr,
        _ => LogStream::Both,
    };

    if follow && json {
        return Err(CliErr::Usage(
            "--json cannot be combined with -f/--follow".into(),
        ));
    }
    if full && follow {
        return Err(CliErr::Usage(
            "--full cannot be combined with -f/--follow".into(),
        ));
    }
    if full && tail_lines.is_some() {
        return Err(CliErr::Usage(
            "--full cannot be combined with -n/--tail".into(),
        ));
    }
    let Some(job_id) = job_id else {
        let usage = if default_follow {
            "ration follow <JOB_ID> [-H HOST] [-n|--tail N] [--stdout|--stderr]"
        } else {
            "ration logs <JOB_ID> [-f|--follow] [-H HOST] [-n|--tail N | --full] [--stdout|--stderr] [--json]"
        };
        return Err(CliErr::Usage(format!("missing job id (usage: {usage})")));
    };

    let cfg = EffectiveConfig::load();
    if follow {
        let res = match host.as_deref() {
            h if client::is_local_host(h) => client::follow_local(&cfg, job_id, stream, tail_lines),
            Some(h) => client::follow_remote(&cfg, h, job_id, stream, tail_lines),
            None => unreachable!(),
        };
        return res
            .map_err(|msg| CliErr::Runtime(annotate_local_not_found(&cfg, host.as_deref(), msg)));
    }

    if full {
        let mut full_stdout = String::new();
        let mut full_stderr = String::new();
        if matches!(stream, LogStream::Stdout | LogStream::Both) {
            fetch_full_log_stream(&cfg, host.as_deref(), job_id, LogStream::Stdout, |chunk| {
                if json {
                    full_stdout.push_str(chunk);
                } else {
                    out_print!("{chunk}");
                }
            })?;
        }
        if matches!(stream, LogStream::Stderr | LogStream::Both) {
            fetch_full_log_stream(&cfg, host.as_deref(), job_id, LogStream::Stderr, |chunk| {
                if json {
                    full_stderr.push_str(chunk);
                } else {
                    eprint!("{chunk}");
                }
            })?;
        }
        if json {
            let out = serde_json::json!({
                "job_id": job_id,
                "stdout": full_stdout,
                "stderr": full_stderr
            });
            out_println!("{}", serde_json::to_string_pretty(&out).unwrap());
        }
        return Ok(0);
    }

    let req = Request::Logs {
        job_id,
        stream,
        tail_lines,
        max_bytes: Some(262_144),
        offset_bytes: None,
        admin_token: None,
    };

    match client::send_to_host(&cfg, host.as_deref(), &req).map_err(CliErr::Runtime)? {
        Response::LogsResult {
            job_id,
            stdout,
            stderr,
            ..
        } => {
            if json {
                let out = serde_json::json!({
                    "job_id": job_id,
                    "stdout": stdout,
                    "stderr": stderr
                });
                out_println!("{}", serde_json::to_string_pretty(&out).unwrap());
            } else {
                if !stdout.is_empty() {
                    out_print!("{stdout}");
                }
                if !stderr.is_empty() {
                    eprint!("{stderr}");
                }
            }
            Ok(0)
        }
        Response::Error { message } => Err(CliErr::Runtime(annotate_local_not_found(
            &cfg,
            host.as_deref(),
            message,
        ))),
        other => Err(CliErr::Runtime(format!("unexpected response: {other:?}"))),
    }
}

const HELP_CANCEL: &str = "\
USAGE:
  ration cancel <JOB_ID>... [-H HOST]

Cancel one or more queued or running jobs.

OPTIONS:
  -H, --host <NAME>        Target host (local or SSH alias)
  -h, --help               Show this help";

fn cmd_cancel(mut parser: Parser, mut host: Option<String>) -> Result<i32, CliErr> {
    let mut job_ids: Vec<JobId> = Vec::new();
    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(HELP_CANCEL)),
            Short('H') | Long("host") => host = Some(parse_host(parser.value()?)?),
            Value(v) => job_ids.push(parse_job_id(v)?),
            other => return Err(other.unexpected().into()),
        }
    }

    if job_ids.is_empty() {
        return Err(CliErr::Usage(
            "missing job id (usage: ration cancel <JOB_ID>... [-H HOST])".into(),
        ));
    }

    let cfg = EffectiveConfig::load();
    let mut exit_code = 0;
    for job_id in job_ids {
        match client::send_to_host(
            &cfg,
            host.as_deref(),
            &Request::Cancel {
                job_id,
                admin_token: None,
            },
        ) {
            Ok(Response::Ok { message }) => out_println!("{message}"),
            Ok(Response::Error { message }) => {
                let message = annotate_local_not_found(&cfg, host.as_deref(), message);
                eprintln!("[ration] error: {message}");
                exit_code = 1;
            }
            Ok(other) => {
                eprintln!("[ration] error: unexpected response: {other:?}");
                exit_code = 1;
            }
            Err(e) => {
                eprintln!("[ration] error: {e}");
                exit_code = 1;
            }
        }
    }
    Ok(exit_code)
}

const HELP_BUDGET: &str = "\
USAGE:
  ration budget [-c|--cpus N] [-m|--mem SIZE] [--reset] [-H HOST]

Show or update the CPU and memory budget (saved in config.json).

OPTIONS:
  -c, --cpus <N>           Set and save the CPU budget
  -m, --mem <SIZE>         Set and save the memory budget (e.g. 512M, 32G)
      --reset              Clear saved CPU and memory budgets (restore host defaults)
  -H, --host <NAME>        Target host (local or SSH alias)
  -h, --help               Show this help";

fn handle_budget_local(
    cfg: &EffectiveConfig,
    max_cpus: Option<u32>,
    max_mem_mb: Option<u64>,
    reset: bool,
) -> Result<String, String> {
    if let Some(resp) = client::send_local_if_running(
        cfg,
        &Request::SetBudget {
            max_cpus,
            max_mem_mb,
            reset,
            admin_token: None,
        },
    )? {
        return match resp {
            Response::Ok { message } => Ok(message),
            Response::Error { message } => Err(message),
            other => Err(format!("unexpected daemon response: {other:?}")),
        };
    }

    if !cfg.config_errors.is_empty() {
        return Err(format!(
            "invalid configuration: {}",
            cfg.config_errors.join("; ")
        ));
    }
    if reset && (max_cpus.is_some() || max_mem_mb.is_some()) {
        return Err("--reset cannot be combined with --cpus or --mem".to_string());
    }
    if !reset && max_cpus.is_none() && max_mem_mb.is_none() {
        return Ok(format!(
            "budget: max_cpus={}, max_mem={}",
            cfg.max_cpus,
            cfg.max_mem_mb
                .map(format_mem_mb_exact)
                .unwrap_or_else(|| "none".into()),
        ));
    }
    if reset {
        config::persist_budget(&cfg.config_path, None, None, true)?;
        let (reset_cpus, reset_mem) = cfg.reset_budget_values();
        return Ok(format!(
            "reset budget: max_cpus={reset_cpus}, max_mem={}",
            reset_mem
                .map(format_mem_mb_exact)
                .unwrap_or_else(|| "none".into()),
        ));
    }

    if max_cpus == Some(0) {
        return Err("max_cpus must be >= 1".to_string());
    }
    if max_mem_mb == Some(0) {
        return Err("max_mem must be > 0".to_string());
    }
    let ceiling = if !cfg.cpu_pool_ids.is_empty() {
        cfg.cpu_pool_ids.len() as u32
    } else {
        cfg.hardware
            .total_cpus
            .max(cfg.max_cpus)
            .max(cfg.env_max_cpus.unwrap_or(0))
            .max(1)
    };
    let clamped_cpus = max_cpus.map(|c| c.min(ceiling));
    config::persist_budget(&cfg.config_path, clamped_cpus, max_mem_mb, false)?;

    let mut changes = Vec::new();
    if let Some(c) = clamped_cpus {
        changes.push(format!("max_cpus={c}"));
    }
    if let Some(m) = max_mem_mb {
        changes.push(format!("max_mem={}", format_mem_mb_exact(m)));
    }
    Ok(format!("updated budget: {}", changes.join(", ")))
}

fn cmd_budget(mut parser: Parser, mut host: Option<String>) -> Result<i32, CliErr> {
    let mut max_cpus: Option<u32> = None;
    let mut max_mem_mb: Option<u64> = None;
    let mut reset = false;

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(HELP_BUDGET)),
            Short('H') | Long("host") => host = Some(parse_host(parser.value()?)?),
            Short('c') | Long("cpus") => {
                max_cpus = Some(parse_pos_u32(parser.value()?, "--cpus")?);
            }
            Short('m') | Long("mem") => {
                max_mem_mb = Some(parse_mem_mb(&parser.value()?.string()?).map_err(CliErr::Usage)?);
            }
            Long("reset") => reset = true,
            other => return Err(other.unexpected().into()),
        }
    }

    if reset && (max_cpus.is_some() || max_mem_mb.is_some()) {
        return Err(CliErr::Usage(
            "--reset cannot be combined with -c/--cpus or -m/--mem".into(),
        ));
    }

    let cfg = EffectiveConfig::load();
    if client::is_local_host(host.as_deref()) {
        let message =
            handle_budget_local(&cfg, max_cpus, max_mem_mb, reset).map_err(CliErr::Runtime)?;
        out_println!("{message}");
        return Ok(0);
    }

    send_ok_op(
        &cfg,
        host.as_deref(),
        &Request::SetBudget {
            max_cpus,
            max_mem_mb,
            reset,
            admin_token: None,
        },
    )
}

const HELP_STATUS: &str = "\
USAGE:
  ration status [-H HOST | -a|--all] [-w|--watch [INTERVAL]] [--json]

Show active jobs, queued jobs, and resource usage (read-only; does not start a daemon).

OPTIONS:
  -H, --host <NAME>        Target host (local or SSH alias; conflicts with --all)
  -a, --all                Show status for local and all configured hosts
  -w, --watch [INTERVAL]   Refresh repeatedly (e.g. 0.5, 2s, 1m; default: 1s; conflicts with --json)
      --json               Output status as JSON
  -h, --help               Show this help";

fn cmd_status(mut parser: Parser, mut host: Option<String>) -> Result<i32, CliErr> {
    let mut all = false;
    let mut json = false;
    let mut watch_secs: Option<f64> = None;

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(HELP_STATUS)),
            Short('H') | Long("host") => host = Some(parse_host(parser.value()?)?),
            Short('a') | Long("all") => all = true,
            Long("json") => json = true,
            Short('w') | Long("watch") => {
                let raw = parser.optional_value().or_else(|| {
                    let mut rest = parser.try_raw_args()?;
                    let next = rest.peek()?;
                    (!next.as_encoded_bytes().starts_with(b"-")).then(|| rest.next().unwrap())
                });
                watch_secs = Some(match raw {
                    Some(v) => {
                        let s = v.string()?;
                        match config::parse_watch_interval_secs(&s) {
                            Ok(secs) => secs.clamp(0.2, 3600.0),
                            Err(_) => {
                                return Err(CliErr::Usage(format!(
                                    "invalid --watch interval '{s}' (expected positive duration like 0.5, 2s, 1m; to combine with -a, use -aw or -a -w)"
                                )));
                            }
                        }
                    }
                    None => 1.0,
                });
            }
            other => return Err(other.unexpected().into()),
        }
    }

    if all && host.is_some() {
        return Err(CliErr::Usage(
            "--all cannot be combined with -H/--host".into(),
        ));
    }
    if watch_secs.is_some() && json {
        return Err(CliErr::Usage(
            "--watch cannot be combined with --json".into(),
        ));
    }

    let cfg = EffectiveConfig::load();
    if let Some(interval) = watch_secs {
        let sleep_dur = Duration::from_secs_f64(interval);
        loop {
            // Render into a buffer before clearing the screen so slow SSH polls do not leave a blank screen.
            let (frame, _) = format_status_frame(&cfg, host.as_deref(), all, false);
            out_print!("\x1b[2J\x1b[H{frame}\n(refreshing every {interval}s — Ctrl-C to exit)\n");
            thread::sleep(sleep_dur);
        }
    }

    let (frame, code) = format_status_frame(&cfg, host.as_deref(), all, json);
    if !frame.is_empty() {
        out_print!("{frame}");
    }
    Ok(code)
}

fn format_status_frame(
    cfg: &EffectiveConfig,
    host: Option<&str>,
    all: bool,
    json: bool,
) -> (String, i32) {
    use std::fmt::Write as _;
    let mut out = String::new();
    if all {
        let map = client::status_all_hosts(cfg);
        let any_err = map.values().any(Result::is_err);
        if json {
            let mut obj = serde_json::Map::new();
            for (h, res) in map {
                match res {
                    Ok(snap) => {
                        obj.insert(h, serde_json::to_value(snap).unwrap());
                    }
                    Err(e) => {
                        obj.insert(h, serde_json::json!({ "error": e }));
                    }
                }
            }
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&serde_json::Value::Object(obj)).unwrap()
            );
        } else {
            for (idx, (h, res)) in map.iter().enumerate() {
                if idx > 0 {
                    let _ = writeln!(out);
                }
                match res {
                    Ok(snap) => format_status_human(&mut out, h, snap),
                    Err(e) => {
                        let _ = writeln!(out, "=== {h} (unreachable) ===\n  {e}");
                    }
                }
            }
        }
        return (out, if any_err { 1 } else { 0 });
    }

    let res = if client::is_local_host(host) {
        client::status_local_no_autostart(cfg)
    } else {
        match client::send_to_host(cfg, host, &Request::Status {}) {
            Ok(Response::Status(snap)) => Ok(snap),
            Ok(Response::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected response: {other:?}")),
            Err(e) => Err(e),
        }
    };
    match res {
        Ok(snap) => {
            if json {
                let _ = writeln!(out, "{}", serde_json::to_string_pretty(&snap).unwrap());
            } else {
                format_status_human(&mut out, host.unwrap_or("local"), &snap);
            }
            (out, 0)
        }
        Err(e) => {
            eprintln!("[ration] error: {e}");
            (out, 1)
        }
    }
}

fn format_status_human(out: &mut String, host_label: &str, snap: &StatusSnapshot) {
    use std::fmt::Write as _;
    let state_tag = if snap.daemon_pid == 0 {
        "NOT RUNNING"
    } else if snap.paused {
        "PAUSED"
    } else if snap.exclusive_active.is_some() {
        "EXCLUSIVE"
    } else if snap.running.is_empty() {
        "IDLE"
    } else {
        "ACTIVE"
    };

    let hw_desc = match (
        snap.hardware.perflevel0_name.as_deref(),
        snap.hardware.perflevel0_cpus,
        snap.hardware.perflevel1_name.as_deref(),
        snap.hardware.perflevel1_cpus,
    ) {
        (Some(n0), Some(c0), Some(n1), Some(c1)) => {
            format!("{} cores ({c0} {n0} + {c1} {n1})", snap.hardware.total_cpus)
        }
        _ => {
            let numa = snap
                .hardware
                .numa_nodes
                .filter(|&n| n > 1)
                .map(|n| format!(", {n} NUMA nodes"))
                .unwrap_or_default();
            format!(
                "{} cores ({}/{}{numa})",
                snap.hardware.total_cpus, snap.hardware.os, snap.hardware.arch
            )
        }
    };
    let ram_desc = snap
        .hardware
        .total_mem_mb
        .map(|m| format!(", {} RAM", format_mem_mb(m)))
        .unwrap_or_default();

    let mode_tag = if snap.allow_submit { "" } else { " lease-only" };
    let _ = writeln!(
        out,
        "=== {host_label} ({}) [{}] ===",
        snap.hostname, state_tag
    );
    if snap.daemon_pid == 0 {
        let _ = writeln!(
            out,
            "  daemon: not running (auto-starts on first job){mode_tag} | hw: {}{ram_desc}",
            hw_desc
        );
    } else {
        let _ = writeln!(
            out,
            "  daemon: pid={} v{} uptime={}s idle_exit={}s{mode_tag} | hw: {}{ram_desc}",
            snap.daemon_pid, snap.version, snap.uptime_secs, snap.idle_secs, hw_desc
        );
    }

    let pool_desc = snap
        .cpu_pool
        .as_deref()
        .map(|p| format!(" | pin_pool={p}"))
        .unwrap_or_default();
    let mem_desc = snap
        .max_mem_mb
        .map(|max| {
            format!(
                " | mem={}/{}",
                format_mem_mb(snap.used_mem_mb),
                format_mem_mb_exact(max)
            )
        })
        .unwrap_or_default();
    let unsized_running = snap
        .running
        .iter()
        .filter(|j| !j.mode.is_exclusive() && j.effective_cpus == 0)
        .count();
    let unsized_desc = if unsized_running > 0 {
        format!(" (+{unsized_running} unsized)")
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "  budget: {}/{} CPUs{unsized_desc}{mem_desc}{pool_desc} | shared_qos={} | running={} queued={}",
        snap.used_cpus,
        snap.max_cpus,
        snap.shared_qos.as_str(),
        snap.running.len(),
        snap.queued.len()
    );

    if !snap.held_locks.is_empty() {
        let lock_str: Vec<String> = snap
            .held_locks
            .iter()
            .map(|(name, id)| format!("{name}(#{id})"))
            .collect();
        let _ = writeln!(out, "  locks:  {}", lock_str.join(", "));
    }

    let now = sys::now_unix_secs();

    if !snap.running.is_empty() {
        let _ = writeln!(out, "  RUNNING:");
        for j in &snap.running {
            let elapsed = j.started_at.map(|s| now.saturating_sub(s)).unwrap_or(0);
            let mut mode_str = if j.assigned_cpus.is_empty() {
                j.mode.display_short(j.effective_cpus)
            } else {
                format!(
                    "{} @ {}",
                    j.mode.display_short(j.effective_cpus),
                    cpuset::format_cpulist(&j.assigned_cpus)
                )
            };
            if j.mem_mb > 0 {
                mode_str.push_str(&format!(" {}", format_mem_mb(j.mem_mb)));
            }
            if !j.locks.is_empty() {
                mode_str.push_str(&format!(" [{}]", j.locks.join(",")));
            }
            let cancelling_tag = if j.cancelling { " [cancelling]" } else { "" };
            let _ = writeln!(
                out,
                "    #{:<4} {:<26} {:>4}s  {}  [{}]{cancelling_tag}",
                j.id,
                mode_str,
                elapsed,
                collapse_whitespace(&j.label),
                short_cwd(&j.cwd)
            );
        }
    }

    if !snap.queued.is_empty() {
        let _ = writeln!(out, "  QUEUED:");
        for (pos, j) in snap.queued.iter().enumerate() {
            let waited = now.saturating_sub(j.submitted_at);
            let mut meta = j.mode.display_short(j.effective_cpus);
            if j.mem_mb > 0 {
                meta.push_str(&format!(" {}", format_mem_mb(j.mem_mb)));
            }
            if !j.locks.is_empty() {
                meta.push_str(&format!(" [{}]", j.locks.join(",")));
            }
            if !j.after.is_empty() {
                let deps: Vec<String> = j.after.iter().map(|d| format!("#{d}")).collect();
                meta.push_str(&format!(" after={}", deps.join(",")));
            }
            if !j.after_any.is_empty() {
                let deps: Vec<String> = j.after_any.iter().map(|d| format!("#{d}")).collect();
                meta.push_str(&format!(" after-any={}", deps.join(",")));
            }
            let waiting_tag = j
                .waiting_on
                .as_deref()
                .map(|w| format!("  (waiting on {w})"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "    pos {}  #{:<4} {:<26} prio={:<3} wait={}s  {}{waiting_tag}",
                pos + 1,
                j.id,
                meta,
                j.priority,
                waited,
                collapse_whitespace(&j.label)
            );
        }
    }

    if !snap.recent.is_empty() {
        let _ = writeln!(out, "  RECENT (last {}):", snap.recent.len().min(5));
        for j in snap.recent.iter().take(5) {
            let dur = match (j.started_at, j.finished_at) {
                (Some(s), Some(f)) => format!("{}s", f.saturating_sub(s)),
                _ => "-".to_string(),
            };
            let code = j
                .exit_code
                .filter(|_| j.state != JobState::Cancelled)
                .map(|c| format!("exit={c}"))
                .unwrap_or_else(|| j.state.as_str().to_string());
            let reason_tag = j
                .cancel_reason
                .as_deref()
                .filter(|_| j.state == JobState::Cancelled)
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "    #{:<4} {:<15} {:>5}  {:<10} {}{reason_tag}",
                j.id,
                j.mode.display_short(j.effective_cpus),
                dur,
                code,
                collapse_whitespace(&j.label)
            );
        }
    }
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn short_cwd(cwd: &str) -> String {
    if cwd.is_empty() {
        return "-".to_string();
    }
    let home = config::home_dir().display().to_string();
    if cwd == home {
        "~".to_string()
    } else if let Some(rest) = cwd.strip_prefix(&home)
        && rest.starts_with('/')
    {
        format!("~{rest}")
    } else {
        cwd.to_string()
    }
}

const HELP_PAUSE: &str = "\
USAGE:
  ration pause [-H HOST]

Hold the queue so no new jobs start; running jobs keep going.

OPTIONS:
  -H, --host <NAME>        Target host (local or SSH alias)
  -h, --help               Show this help";

const HELP_RESUME: &str = "\
USAGE:
  ration resume [-H HOST]

Resume a paused queue.

OPTIONS:
  -H, --host <NAME>        Target host (local or SSH alias)
  -h, --help               Show this help";

const HELP_CLEAN: &str = "\
USAGE:
  ration clean [-H HOST]

Delete recent job history and old submitted job logs.

OPTIONS:
  -H, --host <NAME>        Target host (local or SSH alias)
  -h, --help               Show this help";

fn cmd_simple_host_op(
    mut parser: Parser,
    mut host: Option<String>,
    req: Request,
    help: &'static str,
) -> Result<i32, CliErr> {
    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(help)),
            Short('H') | Long("host") => host = Some(parse_host(parser.value()?)?),
            other => return Err(other.unexpected().into()),
        }
    }

    let cfg = EffectiveConfig::load();
    send_ok_op(&cfg, host.as_deref(), &req)
}

fn send_ok_op(cfg: &EffectiveConfig, host: Option<&str>, req: &Request) -> Result<i32, CliErr> {
    match client::send_to_host(cfg, host, req).map_err(CliErr::Runtime)? {
        Response::Ok { message } => {
            out_println!("{message}");
            Ok(0)
        }
        Response::Error { message } => Err(CliErr::Runtime(message)),
        other => Err(CliErr::Runtime(format!("unexpected response: {other:?}"))),
    }
}

const HELP_CONFIG: &str = "\
USAGE:
  ration config

Print the effective local configuration as JSON.

OPTIONS:
  -h, --help               Show this help";

fn cmd_config(mut parser: Parser) -> Result<i32, CliErr> {
    if let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(HELP_CONFIG)),
            Short('H') | Long("host") => return Err(local_only_err("config")),
            other => return Err(other.unexpected().into()),
        }
    }
    let cfg = EffectiveConfig::load();
    if !cfg.config_errors.is_empty() {
        return Err(CliErr::Runtime(format!(
            "invalid configuration: {}",
            cfg.config_errors.join("; ")
        )));
    }
    out_println!("{}", serde_json::to_string_pretty(&cfg).unwrap());
    if let Ok(Some(Response::Status(snap))) =
        client::send_local_if_running(&cfg, &Request::Status {})
    {
        let mut diffs = Vec::new();
        if snap.max_cpus != cfg.max_cpus {
            diffs.push(format!("max_cpus={}", snap.max_cpus));
        }
        if snap.default_cpus != cfg.default_cpus {
            let def = snap
                .default_cpus
                .map(|c| c.to_string())
                .unwrap_or_else(|| "max_cpus".to_string());
            diffs.push(format!("default_cpus={def}"));
        }
        if snap.max_mem_mb != cfg.max_mem_mb {
            let mem = snap
                .max_mem_mb
                .map(format_mem_mb_exact)
                .unwrap_or_else(|| "none".to_string());
            diffs.push(format!("max_mem={mem}"));
        }
        if snap.cpu_pool != cfg.cpu_pool_spec {
            let pool = snap.cpu_pool.as_deref().unwrap_or("none");
            diffs.push(format!("cpu_pool={pool}"));
        }
        if snap.shared_qos != cfg.shared_qos {
            diffs.push(format!("shared_qos={}", snap.shared_qos.as_str()));
        }
        if snap.idle_secs != cfg.idle_secs {
            diffs.push(format!("idle_secs={}", snap.idle_secs));
        }
        if snap.allow_submit != cfg.allow_submit {
            diffs.push(format!("allow_submit={}", snap.allow_submit));
        }
        if !diffs.is_empty() {
            eprintln!(
                "[ration] note: running daemon (pid={}) uses {}; run `ration daemon stop` to apply new settings",
                snap.daemon_pid,
                diffs.join(", ")
            );
        }
    }
    Ok(0)
}

const HELP_DAEMON: &str = "\
USAGE:
  ration daemon [--lease-only]
  ration daemon status
  ration daemon stop [-f|--force]

Run or manage the local rationd daemon.

SUBCOMMANDS:
  status                   Check whether the local daemon is running (exit 0 or 3)
  stop                     Stop the local daemon if idle (use -f/--force to cancel submitted jobs)

OPTIONS:
      --lease-only         Disable `submit` so the daemon never spawns commands (safe for sandboxed agents)
  -f, --force              With `stop`, force shutdown even if jobs are active
  -h, --help               Show this help";

fn cmd_daemon(mut parser: Parser) -> Result<i32, CliErr> {
    let mut action: Option<String> = None;
    let mut spawned_under_lock = false;
    let mut lease_only = false;
    let mut force = false;

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(HELP_DAEMON)),
            Short('H') | Long("host") => return Err(local_only_err("daemon")),
            Long("spawned-under-lock") if action.is_none() => spawned_under_lock = true,
            Long("lease-only") if action.is_none() => lease_only = true,
            Short('f') | Long("force") if action.as_deref() == Some("stop") => force = true,
            Value(v) if action.is_none() && !spawned_under_lock && !lease_only => {
                let s = v.string()?;
                if matches!(s.as_str(), "status" | "stop") {
                    action = Some(s);
                } else {
                    return Err(CliErr::Usage(format!(
                        "unexpected argument '{s}' (usage: ration daemon [--lease-only] | status | stop [-f|--force])"
                    )));
                }
            }
            other => return Err(other.unexpected().into()),
        }
    }

    if spawned_under_lock {
        sys::close_inherited_fds();
    }

    let mut cfg = EffectiveConfig::load();
    if lease_only {
        cfg.allow_submit = false;
        cfg.idle_secs = 0;
    }
    match action.as_deref() {
        None => daemon::run_daemon(cfg, spawned_under_lock, lease_only)
            .map(|()| 0)
            .map_err(|e| CliErr::Runtime(e.to_string())),
        Some("status") => {
            match client::send_local_if_running(&cfg, &Request::Ping {}).map_err(CliErr::Runtime)? {
                Some(Response::Pong {
                    version,
                    pid,
                    allow_submit,
                }) => {
                    let mode_tag = if allow_submit {
                        ""
                    } else {
                        ", mode=lease-only"
                    };
                    out_println!(
                        "ration daemon running (pid={pid}, version={version}{mode_tag}, socket={})",
                        cfg.socket_path.display()
                    );
                    Ok(0)
                }
                None => {
                    out_println!(
                        "ration daemon is not running (socket={})",
                        cfg.socket_path.display()
                    );
                    Ok(3)
                }
                Some(other) => Err(CliErr::Runtime(format!("unexpected response: {other:?}"))),
            }
        }
        Some("stop") => match client::send_local_if_running(
            &cfg,
            &Request::Shutdown {
                force,
                admin_token: None,
            },
        )
        .map_err(CliErr::Runtime)?
        {
            None => {
                out_println!("ration daemon is not running");
                Ok(0)
            }
            Some(Response::Ok { message }) => {
                out_println!("{message}");
                Ok(0)
            }
            Some(Response::Error { message }) => Err(CliErr::Runtime(message)),
            Some(other) => Err(CliErr::Runtime(format!("unexpected response: {other:?}"))),
        },
        Some(_) => unreachable!(),
    }
}

const HELP_SHIM: &str = "\
USAGE:
  ration shim <install|uninstall|status> [cargo] [--dir DIR]

Install, remove, or inspect the optional cargo PATH shim.

OPTIONS:
      --dir <DIR>          Directory for the shim symlink (default: ~/.local/bin)
  -h, --help               Show this help";

fn cmd_shim(mut parser: Parser) -> Result<i32, CliErr> {
    let mut action: Option<String> = None;
    let mut tool: Option<String> = None;
    let mut dir: Option<PathBuf> = None;

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Err(CliErr::Help(HELP_SHIM)),
            Short('H') | Long("host") => return Err(local_only_err("shim")),
            Long("dir") => dir = Some(PathBuf::from(parser.value()?)),
            Value(v) if action.is_none() => action = Some(v.string()?),
            Value(v) if tool.is_none() => tool = Some(v.string()?),
            other => return Err(other.unexpected().into()),
        }
    }

    let Some(action) = action else {
        return Err(CliErr::Usage(
            "missing shim action (usage: ration shim <install|uninstall|status> [cargo] [--dir DIR])"
                .into(),
        ));
    };

    let tool = tool.as_deref().unwrap_or("cargo");
    match action.as_str() {
        "install" => {
            let msg = shim::install_shim(tool, dir.as_deref()).map_err(CliErr::Runtime)?;
            out_println!("{msg}");
            Ok(0)
        }
        "uninstall" => {
            let msg = shim::uninstall_shim(tool, dir.as_deref()).map_err(CliErr::Runtime)?;
            out_println!("{msg}");
            Ok(0)
        }
        "status" => {
            let msg = shim::shim_status(tool, dir.as_deref()).map_err(CliErr::Runtime)?;
            out_println!("{msg}");
            Ok(0)
        }
        other => Err(CliErr::Usage(format!(
            "unknown shim action '{other}' (expected install, uninstall, or status)"
        ))),
    }
}

fn cmd_internal_remote_run(cfg: &EffectiveConfig) -> i32 {
    let opts = match client::read_remote_run_payload_from_stdin() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[ration] error: {e}");
            return 2;
        }
    };
    if matches!(opts.mode, Mode::Exclusive { cpus: Some(0) }) {
        eprintln!("[ration] error: --cpus 0 cannot be combined with --exclusive");
        return 2;
    }
    if opts.shell.is_some() && !opts.argv.is_empty() {
        eprintln!("[ration] error: --shell cannot be combined with a positional command");
        return 2;
    }
    if opts.argv.is_empty() && opts.shell.is_none() {
        eprintln!("[ration] error: missing command");
        return 2;
    }
    client::watch_stdout_hup();
    match client::run_local_foreground(cfg, &opts) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("[ration] error: {e}");
            1
        }
    }
}

fn cmd_internal_rpc(cfg: &EffectiveConfig) -> i32 {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    if let Err(e) = read_bounded_line(&mut reader, &mut line, MAX_WIRE_LINE_BYTES) {
        let resp = Response::Error {
            message: format!("failed to read rpc request: {e}"),
        };
        let _ = writeln!(io::stdout(), "{}", serde_json::to_string(&resp).unwrap());
        return 1;
    }

    let mut req: Request = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            let resp = Response::Error {
                message: format!("invalid rpc request json: {e}"),
            };
            let _ = writeln!(io::stdout(), "{}", serde_json::to_string(&resp).unwrap());
            return 1;
        }
    };

    // A job submitted from another host runs with this ssh session's cwd and environment,
    // whichever session happened to start the daemon.
    let mut prepared = Ok(());
    if let Request::Submit { cwd, env, .. } = &mut req {
        prepared = runner::resolve_submit_cwd(Some(cwd.as_str())).map(|dir| *cwd = dir);
        if env.is_none() {
            *env = Some(runner::collect_process_env());
        }
    }

    let resp = match req {
        Request::Status {} => match client::status_local_no_autostart(cfg) {
            Ok(snap) => Response::Status(snap),
            Err(message) => Response::Error { message },
        },
        Request::SetBudget {
            max_cpus,
            max_mem_mb,
            reset,
            ..
        } => match handle_budget_local(cfg, max_cpus, max_mem_mb, reset) {
            Ok(message) => Response::Ok { message },
            Err(message) => Response::Error { message },
        },
        other => match prepared.and_then(|()| client::send_local(cfg, &other)) {
            Ok(r) => r,
            Err(message) => Response::Error { message },
        },
    };

    let _ = writeln!(io::stdout(), "{}", serde_json::to_string(&resp).unwrap());
    let _ = io::stdout().flush();
    0
}

fn print_global_help() {
    out_println!(
        concat!(
            "ration {} (rationd) — lightweight job queue for local and remote SSH hosts\n\n",
            "USAGE:\n",
            "  ration [-c N] [-x|--exclusive] [-H HOST] [OPTIONS] -- <COMMAND...>\n",
            "  ration run [OPTIONS] [-- <COMMAND...> | --shell <SCRIPT>]\n",
            "  ration submit [OPTIONS] [--json | --id-only] [-- <COMMAND...> | --shell <SCRIPT>]\n",
            "  ration wait <JOB_ID>... [-H HOST] [-t|--timeout DUR] [--json]\n",
            "  ration logs <JOB_ID> [-f|--follow] [-H HOST] [-n|--tail N | --full] [--stdout|--stderr] [--json]\n",
            "  ration follow <JOB_ID> [-H HOST] [-n|--tail N] [--stdout|--stderr]\n",
            "  ration cancel <JOB_ID>... [-H HOST]\n",
            "  ration status [-H HOST | -a|--all] [-w|--watch [INTERVAL]] [--json]\n",
            "  ration pause [-H HOST]\n",
            "  ration resume [-H HOST]\n",
            "  ration budget [-c|--cpus N] [-m|--mem SIZE] [--reset] [-H HOST]\n",
            "  ration clean [-H HOST]\n",
            "  ration shim <install|uninstall|status> [cargo] [--dir DIR]\n",
            "  ration daemon [--lease-only] | status | stop [-f|--force]\n",
            "  ration config\n\n",
            "Run `ration <SUBCOMMAND> --help` for subcommand options, or `ration -V/--version`.\n\n",
            "EXECUTION OPTIONS:\n",
            exec_options_help!(),
            "\n      --max-wait <DUR>       Give up and exit 124 if still queued after DUR (run only)\n",
            "  -q, --quiet                Suppress status messages on stderr (run only)\n",
            "      --json                 Output submitted job details as JSON (submit only)\n",
            "      --id-only              Output only the submitted job ID (submit only)\n\n",
            "ENVIRONMENT:\n",
            "  RATION_BYPASS=1            Bypass the cargo shim\n",
            "  RATION_MAX_WAIT            Default --max-wait for foreground runs and the cargo shim (e.g. 60, 5m)\n",
            "  RATION_CONFIG              Override config file path (default: ~/.config/rationd/config.json)\n",
            "  RATION_STATE_DIR           Override state directory for socket, lock, and logs\n",
            "  RATION_SOCKET              Override daemon Unix socket path\n",
            "  RATION_MAX_CPUS            Override CPU budget\n",
            "  RATION_DEFAULT_CPUS        Default -c reservation for shared jobs (default: max_cpus; 0 for unrationed)\n",
            "  RATION_MAX_MEM             Override memory budget (e.g. 48G)\n",
            "  RATION_CPU_POOL            Linux CPU list to pin jobs to (e.g. 0-63 or 0-15,32-47)\n",
            "  RATION_SHARED_QOS          Override shared QoS (auto|background|none)\n",
            "  RATION_IDLE_SECS           Auto-exit daemon after N idle seconds (default: 600; 0 disables)\n",
            "  RATION_ALLOW_SUBMIT        Set to 0/false for lease-only mode (disables `submit`)\n",
            "  RATION_HOSTS               Comma-separated SSH hosts shown in `ration status --all`"
        ),
        env!("CARGO_PKG_VERSION")
    );
}
