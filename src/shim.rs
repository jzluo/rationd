use crate::client;
use crate::config::{EffectiveConfig, home_dir};
use crate::protocol::{Mode, RunOptions};
use crate::sys;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
enum CargoAction {
    PassThrough,
    Shared { cpus: Option<u32>, subcmd: String },
    Exclusive { subcmd: String },
}

const CARGO_SHARED_SUBCMDS: &[&str] = &[
    "build",
    "b",
    "check",
    "c",
    "test",
    "t",
    "clippy",
    "doc",
    "d",
    "install",
    "rustc",
    "rustdoc",
    "nextest",
    "miri",
    "fix",
    "publish",
    "package",
    "tarpaulin",
    "llvm-cov",
];

const CARGO_EXCLUSIVE_SUBCMDS: &[&str] = &["bench", "criterion", "flamegraph"];

/// Detect if `ration` was invoked via a `cargo` symlink shim (e.g. `~/.local/bin/cargo`).
pub fn invoked_as_cargo_shim() -> bool {
    std::env::args_os()
        .next()
        .and_then(|arg0| Path::new(&arg0).file_name().map(|n| n == "cargo"))
        .unwrap_or(false)
}

const MAX_SHIM_DEPTH: u32 = 16;

pub fn run_cargo_shim(raw_args: &[OsString]) -> i32 {
    let my_pid = std::process::id().to_string();
    // Same-PID guard catches direct `exec()` self-loops while allowing child processes
    // (`cargo xtask`, `build.rs`, `trybuild`, etc.) to invoke `cargo` cleanly.
    if std::env::var("RATION_SHIM_PID").ok().as_deref() == Some(my_pid.as_str()) {
        eprintln!("[ration] error: detected recursive cargo shim exec loop; check PATH");
        return 127;
    }
    let depth: u32 = std::env::var("RATION_SHIM_DEPTH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if depth >= MAX_SHIM_DEPTH {
        eprintln!(
            "[ration] error: exceeded max nested cargo shim depth ({MAX_SHIM_DEPTH}); check PATH"
        );
        return 127;
    }

    let Some(real_cargo) = find_real_cargo() else {
        eprintln!(
            "[ration] error: could not locate real `cargo` binary on PATH or ~/.cargo/bin/cargo"
        );
        return 127;
    };

    if crate::config::env_is_truthy("RATION_BYPASS") {
        return exec_real_cargo(&real_cargo, raw_args, &my_pid, depth + 1);
    }

    let str_args: Vec<String> = raw_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    let action = classify_cargo_args(&str_args);
    let (mode, subcmd) = match action {
        CargoAction::PassThrough => {
            return exec_real_cargo(&real_cargo, raw_args, &my_pid, depth + 1);
        }
        CargoAction::Shared { cpus, subcmd } => (Mode::Shared { cpus }, subcmd),
        CargoAction::Exclusive { subcmd } => (Mode::Exclusive { cpus: None }, subcmd),
    };

    let cfg = EffectiveConfig::load();
    if let Some(outer) = client::inside_live_job(&cfg) {
        if mode.is_exclusive() && !outer.is_exclusive() {
            outer.warn_ignored("--exclusive");
        }
        return exec_real_cargo(&real_cargo, raw_args, &my_pid, depth + 1);
    }

    let mut argv = Vec::with_capacity(str_args.len() + 1);
    argv.push(real_cargo.display().to_string());
    argv.extend(str_args.iter().cloned());

    let opts = RunOptions {
        mode,
        priority: 0,
        label: format!("cargo {subcmd}"),
        cwd: None,
        argv,
        shell: None,
        env_caps: true,
        mem_mb: 0,
        locks: Vec::new(),
        after: Vec::new(),
        after_any: Vec::new(),
        time_limit_secs: None,
        max_wait_secs: crate::config::env_duration_secs("RATION_MAX_WAIT"),
        quiet: false,
        set_env: Default::default(),
    };

    match client::run_local_foreground(&cfg, &opts) {
        Ok(code) => code,
        Err(e) if mode.is_exclusive() || !cfg.config_errors.is_empty() => {
            eprintln!("[ration] error: {e}");
            1
        }
        Err(e) => {
            eprintln!("[ration] warning: daemon error ({e}); running real cargo directly");
            exec_real_cargo(&real_cargo, raw_args, &my_pid, depth + 1)
        }
    }
}

fn exec_real_cargo(
    real_cargo: &Path,
    raw_args: &[OsString],
    pid_str: &str,
    next_depth: u32,
) -> i32 {
    let mut cmd = std::process::Command::new(real_cargo);
    cmd.args(raw_args)
        .env("RATION_SHIM_PID", pid_str)
        .env("RATION_SHIM_DEPTH", next_depth.to_string());
    use std::os::unix::process::CommandExt;
    let err = cmd.exec();
    eprintln!("[ration] failed to exec {}: {err}", real_cargo.display());
    127
}

fn classify_cargo_args(args: &[String]) -> CargoAction {
    let mut i = 0;
    let mut subcmd: Option<String> = None;

    while i < args.len() {
        let a = args[i].as_str();
        if i == 0 && a.starts_with('+') {
            i += 1;
            continue;
        }
        if a == "--" {
            return CargoAction::PassThrough;
        }
        if a == "-h" || a == "--help" || a == "-V" || a == "--version" || a == "--list" {
            return CargoAction::PassThrough;
        }
        if matches!(a, "--color" | "--config" | "-C" | "-Z" | "--explain") {
            if args.get(i + 1).is_some_and(|next| !next.starts_with('-')) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        subcmd = Some(a.to_string());
        i += 1;
        break;
    }

    let Some(subcmd) = subcmd else {
        return CargoAction::PassThrough;
    };

    let mut explicit_jobs: Option<u32> = None;
    let mut no_run = false;
    let mut j = i;
    while j < args.len() {
        let a = args[j].as_str();
        if a == "--" {
            break;
        }
        if a == "-h" || a == "--help" || a == "-V" || a == "--version" {
            return CargoAction::PassThrough;
        }
        if a == "--no-run" {
            no_run = true;
            j += 1;
            continue;
        }
        if a == "-j" || a == "--jobs" {
            // Only consume next token when it is actually a value (not `--help` or `--`).
            if let Some(next) = args.get(j + 1)
                && !next.starts_with('-')
            {
                if let Ok(val) = next.parse::<u32>()
                    && val > 0
                {
                    explicit_jobs = Some(val);
                }
                j += 2;
            } else {
                j += 1;
            }
            continue;
        }
        if let Some(rest) = a.strip_prefix("--jobs=") {
            if let Ok(val) = rest.parse::<u32>()
                && val > 0
            {
                explicit_jobs = Some(val);
            }
        } else if let Some(rest) = a.strip_prefix("-j")
            && !rest.is_empty()
            && let Ok(val) = rest.parse::<u32>()
            && val > 0
        {
            explicit_jobs = Some(val);
        }
        j += 1;
    }

    if subcmd == "bench" && no_run {
        CargoAction::Shared {
            cpus: explicit_jobs,
            subcmd,
        }
    } else if CARGO_EXCLUSIVE_SUBCMDS.contains(&subcmd.as_str()) {
        CargoAction::Exclusive { subcmd }
    } else if CARGO_SHARED_SUBCMDS.contains(&subcmd.as_str()) {
        CargoAction::Shared {
            cpus: explicit_jobs,
            subcmd,
        }
    } else {
        CargoAction::PassThrough
    }
}

fn find_real_cargo() -> Option<PathBuf> {
    // Fail closed if we cannot identify our own binary path to avoid self-exec recursion.
    let self_canon = std::env::current_exe().and_then(fs::canonicalize).ok()?;

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("cargo");
            if sys::is_executable(&cand) {
                if let Ok(canon) = fs::canonicalize(&cand)
                    && (canon == self_canon || is_ration_symlink(&cand))
                {
                    continue;
                }
                return Some(cand);
            }
        }
    }

    let fallback = home_dir().join(".cargo").join("bin").join("cargo");
    if sys::is_executable(&fallback)
        && let Ok(canon) = fs::canonicalize(&fallback)
        && canon != self_canon
        && !is_ration_symlink(&fallback)
    {
        return Some(fallback);
    }

    None
}

fn is_ration_symlink(path: &Path) -> bool {
    let Ok(target) = fs::read_link(path) else {
        return false;
    };
    target.file_name().and_then(|n| n.to_str()) == Some("ration")
}

fn default_shim_dir() -> PathBuf {
    home_dir().join(".local").join("bin")
}

fn validate_shim_tool(tool: &str) -> Result<(), String> {
    if tool != "cargo" {
        return Err(format!(
            "unsupported shim target '{tool}' (currently supported: cargo)"
        ));
    }
    Ok(())
}

pub fn install_shim(tool: &str, dir: Option<&Path>) -> Result<String, String> {
    let ration_exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| format!("failed to resolve ration executable: {e}"))?;
    install_shim_for_exe(tool, dir, &ration_exe)
}

fn install_shim_for_exe(
    tool: &str,
    dir: Option<&Path>,
    ration_exe: &Path,
) -> Result<String, String> {
    validate_shim_tool(tool)?;
    let dir = dir.map(PathBuf::from).unwrap_or_else(default_shim_dir);
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;

    let shim_target = sys::stable_exe_path(ration_exe);

    let shim_path = dir.join(tool);
    if shim_path.symlink_metadata().is_ok() {
        let existing_canon = fs::canonicalize(&shim_path).ok();
        if existing_canon.as_deref() == Some(ration_exe) {
            let shown = fs::read_link(&shim_path).unwrap_or_else(|_| ration_exe.to_path_buf());
            return Ok(format!(
                "shim already installed: {} -> {}",
                shim_path.display(),
                shown.display()
            ));
        }
        // Allow updating an outdated/dangling ration symlink cleanly.
        if is_ration_symlink(&shim_path) {
            let _ = fs::remove_file(&shim_path);
        } else {
            return Err(format!(
                "refusing to overwrite existing non-ration file at {}",
                shim_path.display()
            ));
        }
    }

    symlink(&shim_target, &shim_path).map_err(|e| {
        format!(
            "failed to create symlink {} -> {}: {e}",
            shim_path.display(),
            shim_target.display()
        )
    })?;

    let mut msg = format!(
        "installed shim: {} -> {}",
        shim_path.display(),
        shim_target.display()
    );

    if let Some(real) = find_real_cargo() {
        let dir_idx = path_index(&dir);
        let real_idx = real.parent().and_then(path_index);
        match (dir_idx, real_idx) {
            (Some(d), Some(r)) if d < r => {
                msg.push_str(&format!(
                    "\nPATH check OK: {} precedes {} (real cargo: {})",
                    dir.display(),
                    real.parent().unwrap().display(),
                    real.display()
                ));
            }
            _ => {
                msg.push_str(&format!(
                    "\nWARNING: ensure `{}` comes BEFORE `{}` in your PATH so the shim takes effect.",
                    dir.display(),
                    real.parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                ));
            }
        }
    }

    Ok(msg)
}

pub fn uninstall_shim(tool: &str, dir: Option<&Path>) -> Result<String, String> {
    validate_shim_tool(tool)?;
    let dir = dir.map(PathBuf::from).unwrap_or_else(default_shim_dir);
    let shim_path = dir.join(tool);
    if shim_path.symlink_metadata().is_err() {
        return Ok(format!("no shim found at {}", shim_path.display()));
    }
    let ration_exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| format!("failed to resolve ration executable: {e}"))?;
    let existing_canon = fs::canonicalize(&shim_path).ok();
    if existing_canon.as_ref() != Some(&ration_exe) && !is_ration_symlink(&shim_path) {
        return Err(format!(
            "refusing to remove {}: it does not point to ration",
            shim_path.display()
        ));
    }
    fs::remove_file(&shim_path)
        .map_err(|e| format!("failed to remove {}: {e}", shim_path.display()))?;
    Ok(format!("removed shim: {}", shim_path.display()))
}

pub fn shim_status(tool: &str, dir: Option<&Path>) -> Result<String, String> {
    validate_shim_tool(tool)?;
    let dir = dir.map(PathBuf::from).unwrap_or_else(default_shim_dir);
    let shim_path = dir.join(tool);
    let ration_exe = std::env::current_exe().and_then(fs::canonicalize).ok();
    let has_entry = shim_path.symlink_metadata().is_ok();
    let points_to_ration = has_entry
        && ((ration_exe.is_some() && fs::canonicalize(&shim_path).ok() == ration_exe)
            || is_ration_symlink(&shim_path));
    let real = find_real_cargo();
    let real_str = real
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "not found".to_string());

    if !points_to_ration {
        return Ok(format!(
            "{tool}: not installed (expected at {})\nreal {tool}: {real_str}",
            shim_path.display()
        ));
    }

    let target = fs::read_link(&shim_path)
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    if !shim_path.exists() {
        return Ok(format!(
            "{tool}: broken ({} -> {target}; target missing — run `ration shim install {tool}`)\nreal {tool}: {real_str}",
            shim_path.display()
        ));
    }

    let path_note = match (
        path_index(&dir),
        real.as_ref().and_then(|r| r.parent()).and_then(path_index),
    ) {
        (Some(d), Some(r)) if d < r => format!(
            "PATH: active ({} precedes {})",
            dir.display(),
            real.as_ref().unwrap().parent().unwrap().display()
        ),
        (Some(_), Some(_)) => format!(
            "PATH: shadowed (ensure `{}` precedes `{}` in PATH)",
            dir.display(),
            real.as_ref().unwrap().parent().unwrap().display()
        ),
        (Some(_), None) => format!("PATH: active ({} is on PATH)", dir.display()),
        (None, _) => format!("PATH: inactive (`{}` is not on PATH)", dir.display()),
    };
    Ok(format!(
        "{tool}: installed ({} -> {target})\n{path_note}\nreal {tool}: {real_str}",
        shim_path.display()
    ))
}

fn path_index(target: &Path) -> Option<usize> {
    let target_canon = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let path_var = std::env::var_os("PATH")?;
    for (idx, dir) in std::env::split_paths(&path_var).enumerate() {
        let canon = fs::canonicalize(&dir).unwrap_or(dir);
        if canon == target_canon {
            return Some(idx);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn classifies_cargo_subcommands() {
        assert_eq!(
            classify_cargo_args(&s(&["build", "--release"])),
            CargoAction::Shared {
                cpus: None,
                subcmd: "build".into()
            }
        );
        assert_eq!(
            classify_cargo_args(&s(&["+nightly", "test", "-j", "6", "--", "--nocapture"])),
            CargoAction::Shared {
                cpus: Some(6),
                subcmd: "test".into()
            }
        );
        assert_eq!(
            classify_cargo_args(&s(&["check", "--jobs=2"])),
            CargoAction::Shared {
                cpus: Some(2),
                subcmd: "check".into()
            }
        );
        assert_eq!(
            classify_cargo_args(&s(&["bench", "--bench", "kernel"])),
            CargoAction::Exclusive {
                subcmd: "bench".into()
            }
        );
        assert_eq!(
            classify_cargo_args(&s(&["--version"])),
            CargoAction::PassThrough
        );
        assert_eq!(
            classify_cargo_args(&s(&["metadata", "--format-version=1"])),
            CargoAction::PassThrough
        );
        assert_eq!(
            classify_cargo_args(&s(&["build", "--help"])),
            CargoAction::PassThrough
        );
        assert_eq!(
            classify_cargo_args(&s(&["build", "-j", "--help"])),
            CargoAction::PassThrough
        );
        assert_eq!(
            classify_cargo_args(&s(&["run", "--", "--port", "8080"])),
            CargoAction::PassThrough
        );
        assert_eq!(classify_cargo_args(&s(&["r"])), CargoAction::PassThrough);
        assert_eq!(
            classify_cargo_args(&s(&["criterion"])),
            CargoAction::Exclusive {
                subcmd: "criterion".into()
            }
        );
        assert_eq!(
            classify_cargo_args(&s(&["bench", "--no-run"])),
            CargoAction::Shared {
                cpus: None,
                subcmd: "bench".into()
            }
        );
        assert_eq!(
            classify_cargo_args(&s(&["bench", "--no-run", "-j", "4"])),
            CargoAction::Shared {
                cpus: Some(4),
                subcmd: "bench".into()
            }
        );
        assert_eq!(
            classify_cargo_args(&s(&["clippy", "--version"])),
            CargoAction::PassThrough
        );
        assert_eq!(
            classify_cargo_args(&s(&["test", "-V"])),
            CargoAction::PassThrough
        );
        assert_eq!(
            classify_cargo_args(&s(&["bench", "--", "--version"])),
            CargoAction::Exclusive {
                subcmd: "bench".into()
            }
        );
    }

    #[test]
    fn stable_shim_target_prefers_unversioned_homebrew_links() {
        let root = std::env::temp_dir().join(format!("rationd-shim-brew-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        let cellar_v1_bin = root.join("Cellar/ration/0.1.0/bin");
        let cellar_v2_bin = root.join("Cellar/ration/0.2.0/bin");
        fs::create_dir_all(&cellar_v1_bin).unwrap();
        fs::create_dir_all(&cellar_v2_bin).unwrap();
        fs::create_dir_all(root.join("opt")).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();

        let v1_exe = cellar_v1_bin.join("ration");
        let v2_exe = cellar_v2_bin.join("ration");
        fs::write(&v1_exe, b"v1").unwrap();
        fs::write(&v2_exe, b"v2").unwrap();
        let v1_canon = fs::canonicalize(&v1_exe).unwrap();
        let v2_canon = fs::canonicalize(&v2_exe).unwrap();
        let prefix_canon = fs::canonicalize(&root).unwrap();

        // Without Homebrew links, falls back to the canonicalized Cellar path.
        assert_eq!(sys::stable_exe_path(&v1_canon), v1_canon);

        // Falls back to `<prefix>/bin/ration` when `opt/` link is absent.
        let bin_link = root.join("bin/ration");
        symlink("../Cellar/ration/0.1.0/bin/ration", &bin_link).unwrap();
        assert_eq!(
            sys::stable_exe_path(&v1_canon),
            prefix_canon.join("bin/ration")
        );

        // Prefers `<prefix>/opt/<formula>/bin/ration` when present and matching.
        let opt_link = root.join("opt/ration");
        symlink("../Cellar/ration/0.1.0", &opt_link).unwrap();
        let target = sys::stable_exe_path(&v1_canon);
        assert_eq!(target, prefix_canon.join("opt/ration/bin/ration"));

        // Fresh `install_shim_for_exe` installs the unversioned `opt/<formula>/bin/ration` link
        // and stays idempotent on repeat runs.
        let shim_dir = root.join("shim");
        fs::create_dir_all(&shim_dir).unwrap();
        let cargo_shim = shim_dir.join("cargo");
        let installed = install_shim_for_exe("cargo", Some(&shim_dir), &v1_canon).unwrap();
        assert!(installed.starts_with("installed shim:"));
        assert_eq!(fs::read_link(&cargo_shim).unwrap(), target);
        let repeat = install_shim_for_exe("cargo", Some(&shim_dir), &v1_canon).unwrap();
        assert!(repeat.starts_with("shim already installed:"));
        assert_eq!(fs::read_link(&cargo_shim).unwrap(), target);

        // Simulating `brew upgrade` (repointing opt/ration to 0.2.0 and removing 0.1.0)
        // keeps the installed cargo shim working.
        fs::remove_file(&opt_link).unwrap();
        symlink("../Cellar/ration/0.2.0", &opt_link).unwrap();
        fs::remove_file(&bin_link).unwrap();
        symlink("../Cellar/ration/0.2.0/bin/ration", &bin_link).unwrap();
        fs::remove_dir_all(root.join("Cellar/ration/0.1.0")).unwrap();
        assert_eq!(fs::canonicalize(&cargo_shim).unwrap(), v2_canon);

        // Ignores live stale links pointing at a different executable.
        let other_bin = root.join("Cellar/ration/0.3.0/bin");
        fs::create_dir_all(&other_bin).unwrap();
        let v3_exe = other_bin.join("ration");
        fs::write(&v3_exe, b"v3").unwrap();
        let v3_canon = fs::canonicalize(&v3_exe).unwrap();
        assert_eq!(sys::stable_exe_path(&v3_canon), v3_canon);

        // Existing custom aliases resolving to `ration_exe` are preserved even under Homebrew.
        let custom_dir = root.join("custom");
        fs::create_dir_all(&custom_dir).unwrap();
        let alias_bin = root.join("rq");
        symlink(&v2_canon, &alias_bin).unwrap();
        let custom_cargo = custom_dir.join("cargo");
        symlink(&alias_bin, &custom_cargo).unwrap();
        let kept = install_shim_for_exe("cargo", Some(&custom_dir), &v2_canon).unwrap();
        assert!(kept.starts_with("shim already installed:"));
        assert_eq!(fs::read_link(&custom_cargo).unwrap(), alias_bin);

        // Existing non-ration files are still refused.
        let conflict_dir = root.join("conflict");
        fs::create_dir_all(&conflict_dir).unwrap();
        fs::write(conflict_dir.join("cargo"), b"real cargo").unwrap();
        let err = install_shim_for_exe("cargo", Some(&conflict_dir), &v2_canon).unwrap_err();
        assert!(err.contains("refusing to overwrite"));

        let _ = fs::remove_dir_all(&root);
    }
}
