use crate::cpuset;
use crate::sys::{self, HardwareInfo};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_MEM_MB: u64 = 1024 * 1024 * 1024; // 1 PiB ceiling to prevent arithmetic overflow
const MAX_DURATION_SECS: u64 = 100 * 365 * 86_400; // 100 years; keeps Instant::checked_add safe

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SharedQos {
    Auto,
    Background,
    None,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ResolvedQos {
    Background,
    Utility,
    Nice,
    None,
}

impl SharedQos {
    fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "background" => Ok(Self::Background),
            "none" => Ok(Self::None),
            other => Err(format!(
                "invalid shared_qos '{other}': expected auto, background, or none"
            )),
        }
    }

    fn resolve(self) -> ResolvedQos {
        match self {
            Self::Auto => {
                if cfg!(target_os = "macos") {
                    ResolvedQos::Utility
                } else {
                    ResolvedQos::Nice
                }
            }
            Self::Background => {
                if cfg!(target_os = "macos") {
                    ResolvedQos::Background
                } else {
                    ResolvedQos::Nice
                }
            }
            Self::None => ResolvedQos::None,
        }
    }
}

impl ResolvedQos {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Utility => "utility",
            Self::Nice => "nice",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostConfig {
    pub ssh_target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ration_bin: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh_args: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    max_cpus: Option<u32>,
    default_cpus: Option<u32>,
    max_mem: Option<String>,
    cpu_pool: Option<String>,
    cpu_quota: Option<bool>,
    shared_qos: Option<SharedQos>,
    idle_secs: Option<u64>,
    allow_submit: Option<bool>,
    #[serde(default)]
    hosts: BTreeMap<String, HostConfig>,
    #[serde(flatten)]
    unknown: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EffectiveConfig {
    pub max_cpus: u32,
    #[serde(skip)]
    pub env_max_cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_cpus: Option<u32>,
    #[serde(
        rename = "max_mem",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_mem_mb_exact"
    )]
    pub max_mem_mb: Option<u64>,
    #[serde(skip)]
    pub env_max_mem_mb: Option<u64>,
    #[serde(rename = "cpu_pool", skip_serializing_if = "Option::is_none")]
    pub cpu_pool_spec: Option<String>,
    /// Resolved `cpu_quota` setting (false off Linux).
    pub cpu_quota: bool,
    /// Config-file `cpu_quota` default (ignoring `RATION_CPU_QUOTA`), used when a job does not
    /// set `RATION_CPU_QUOTA`.
    #[serde(skip)]
    pub cpu_quota_file: bool,
    /// Populated by `ration config` on Linux with the cgroup v2 CPU limit status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_cpu_quota: Option<String>,
    #[serde(skip)]
    pub cpu_pool_ids: Vec<u32>,
    #[serde(rename = "shared_qos")]
    shared_qos_setting: SharedQos,
    #[serde(rename = "effective_shared_qos")]
    pub shared_qos: ResolvedQos,
    pub idle_secs: u64,
    pub allow_submit: bool,
    #[serde(skip)]
    pub config_errors: Vec<String>,
    pub config_path: PathBuf,
    pub socket_path: PathBuf,
    #[serde(skip)]
    pub owns_socket_dir: bool,
    pub lock_path: PathBuf,
    pub logs_dir: PathBuf,
    pub next_id_path: PathBuf,
    pub daemon_log_path: PathBuf,
    #[serde(skip)]
    pub admin_token_path: PathBuf,
    pub hosts: BTreeMap<String, HostConfig>,
    pub hardware: HardwareInfo,
}

impl EffectiveConfig {
    pub fn load() -> Self {
        let config_path = default_config_path();
        let mut config_errors = Vec::new();
        let file_cfg = load_config_file(&config_path, &mut config_errors);

        let env_max_cpus = env_u32("RATION_MAX_CPUS");
        let explicit_max_cpus = env_max_cpus.or(file_cfg.max_cpus);

        // Use `env::var` instead of `env_non_empty` so `RATION_CPU_POOL=""` overrides a
        // file-configured `cpu_pool`.
        let raw_cpu_pool = std::env::var("RATION_CPU_POOL").ok().or(file_cfg.cpu_pool);
        let allowed_cpus = sys::detect_allowed_cpus();
        let present_cpus = sys::detect_present_cpus();
        let hw = HardwareInfo::detect_with_allowed(allowed_cpus.clone());

        let cpu_pool_ids = resolve_cpu_pool_ids(
            cfg!(target_os = "linux"),
            raw_cpu_pool.as_deref(),
            &allowed_cpus,
            &present_cpus,
            &mut config_errors,
        );

        let env_cpu_quota =
            env_non_empty("RATION_CPU_QUOTA").and_then(|raw| match parse_bool(&raw) {
                Some(b) => Some(b),
                None => {
                    eprintln!("[ration] warning: invalid RATION_CPU_QUOTA '{raw}' (ignoring)");
                    None
                }
            });
        let cpu_quota_file = file_cfg.cpu_quota.unwrap_or(true);
        let cpu_quota = cfg!(target_os = "linux") && env_cpu_quota.unwrap_or(cpu_quota_file);

        let max_cpus = default_budget_cpus(&hw, cpu_pool_ids.len(), explicit_max_cpus);

        let cpu_pool_spec =
            (!cpu_pool_ids.is_empty()).then(|| cpuset::format_cpulist(&cpu_pool_ids));

        let env_max_mem_mb = env_non_empty("RATION_MAX_MEM").and_then(|s| match parse_mem_mb(&s) {
            Ok(mb) => Some(mb),
            Err(e) => {
                eprintln!("[ration] warning: invalid RATION_MAX_MEM '{s}': {e} (ignoring)");
                None
            }
        });
        let file_max_mem_mb = file_cfg
            .max_mem
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| match parse_mem_mb(&s) {
                Ok(mb) => Some(mb),
                Err(e) => {
                    eprintln!("[ration] warning: invalid max_mem '{s}': {e} (using auto)");
                    None
                }
            });
        let max_mem_mb = env_max_mem_mb.or(file_max_mem_mb).or(hw.total_mem_mb);

        let default_cpus = env_u32("RATION_DEFAULT_CPUS").or(file_cfg.default_cpus);

        let shared_qos_setting = env_non_empty("RATION_SHARED_QOS")
            .and_then(|s| match SharedQos::parse(&s) {
                Ok(q) => Some(q),
                Err(_) => {
                    eprintln!("[ration] warning: invalid RATION_SHARED_QOS '{s}' (ignoring)");
                    None
                }
            })
            .or(file_cfg.shared_qos)
            .unwrap_or(SharedQos::Auto);
        let shared_qos = shared_qos_setting.resolve();

        let idle_secs = env_u64("RATION_IDLE_SECS")
            .or(file_cfg.idle_secs)
            .unwrap_or(600);

        let env_allow_submit = match env_non_empty("RATION_ALLOW_SUBMIT") {
            Some(raw) => match parse_bool(&raw) {
                Some(b) => Some(b),
                None => {
                    let msg = format!(
                        "invalid RATION_ALLOW_SUBMIT '{raw}' (expected true/false, yes/no, on/off, or 1/0)"
                    );
                    eprintln!("[ration] error: {msg}");
                    config_errors.push(msg);
                    // Fail closed on invalid security setting.
                    Some(false)
                }
            },
            None => None,
        };
        let allow_submit = env_allow_submit.or(file_cfg.allow_submit).unwrap_or(true);

        let explicit_state_dir = env_non_empty("RATION_STATE_DIR")
            .map(PathBuf::from)
            .map(absolutize_path);
        let explicit_socket = env_non_empty("RATION_SOCKET")
            .map(PathBuf::from)
            .map(absolutize_path);

        let home = home_dir();
        let hostname = sys::hostname();
        let paths = resolve_state_paths(PathInputs {
            is_linux: cfg!(target_os = "linux"),
            euid: sys::current_euid(),
            hostname: &hostname,
            home: &home,
            explicit_state_dir,
            explicit_socket,
            xdg_state_home: env_non_empty("XDG_STATE_HOME")
                .map(PathBuf::from)
                .map(absolutize_path),
            xdg_cache_home: env_non_empty("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .map(absolutize_path),
        });

        let mut hosts = file_cfg.hosts;
        if let Some(extra) = env_non_empty("RATION_HOSTS") {
            for entry in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                hosts
                    .entry(entry.to_string())
                    .or_insert_with(|| HostConfig {
                        ssh_target: entry.to_string(),
                        ration_bin: None,
                        ssh_args: Vec::new(),
                    });
            }
        }

        Self {
            max_cpus,
            env_max_cpus,
            default_cpus,
            max_mem_mb,
            env_max_mem_mb,
            cpu_pool_spec,
            cpu_quota,
            cpu_quota_file,
            effective_cpu_quota: None,
            cpu_pool_ids,
            shared_qos_setting,
            shared_qos,
            idle_secs,
            allow_submit,
            config_errors,
            config_path,
            socket_path: paths.socket_path,
            owns_socket_dir: paths.owns_socket_dir,
            lock_path: paths.lock_path,
            logs_dir: paths.logs_dir,
            next_id_path: paths.next_id_path,
            daemon_log_path: paths.daemon_log_path,
            admin_token_path: paths.admin_token_path,
            hosts,
            hardware: hw,
        }
    }

    pub fn reset_budget_values(&self) -> (u32, Option<u64>) {
        let reset_cpus =
            default_budget_cpus(&self.hardware, self.cpu_pool_ids.len(), self.env_max_cpus);
        let reset_mem = self.env_max_mem_mb.or(self.hardware.total_mem_mb);
        (reset_cpus, reset_mem)
    }

    pub fn resolve_host(&self, host: &str) -> Result<HostConfig, String> {
        if !self.config_errors.is_empty() {
            return Err(format!(
                "refusing to resolve remote host '{host}' with invalid configuration: {}",
                self.config_errors.join("; ")
            ));
        }
        if let Some(cfg) = self.hosts.get(host) {
            validate_ssh_target(&cfg.ssh_target)?;
            return Ok(cfg.clone());
        }
        validate_ssh_target(host)?;
        Ok(HostConfig {
            ssh_target: host.to_string(),
            ration_bin: None,
            ssh_args: Vec::new(),
        })
    }
}

pub fn default_budget_cpus(hw: &HardwareInfo, pool_len: usize, override_cpus: Option<u32>) -> u32 {
    let hw_cpus = hw.total_cpus.max(1);
    if pool_len > 0 {
        let pool_u32 = pool_len as u32;
        override_cpus
            .map(|m| m.clamp(1, pool_u32))
            // Respect container CPU quotas (`hw.total_cpus`) even when `cpu_pool` is set.
            .unwrap_or_else(|| pool_u32.min(hw_cpus))
    } else {
        override_cpus.map(|m| m.max(1)).unwrap_or(hw_cpus)
    }
}

fn resolve_cpu_pool_ids(
    is_linux: bool,
    raw_cpu_pool: Option<&str>,
    allowed_cpus: &[u32],
    present_cpus: &[u32],
    config_errors: &mut Vec<String>,
) -> Vec<u32> {
    if !is_linux {
        return Vec::new();
    }
    let Some(raw_spec) = raw_cpu_pool else {
        return Vec::new();
    };
    let spec = raw_spec.trim();
    if spec.is_empty() || spec.eq_ignore_ascii_case("none") || spec.eq_ignore_ascii_case("off") {
        return Vec::new();
    }
    match cpuset::parse_cpulist(spec) {
        Ok(mut ids) => {
            if !present_cpus.is_empty() {
                let present_set: BTreeSet<u32> = present_cpus.iter().copied().collect();
                let invalid: Vec<u32> = ids
                    .iter()
                    .copied()
                    .filter(|id| !present_set.contains(id))
                    .collect();
                if !invalid.is_empty() {
                    let msg = format!(
                        "cpu_pool '{spec}' contains CPUs not present on host ({})",
                        cpuset::format_cpulist(&invalid)
                    );
                    eprintln!("[ration] warning: {msg}");
                    config_errors.push(msg);
                    return Vec::new();
                }
            }
            if !allowed_cpus.is_empty() {
                let allowed_set: BTreeSet<u32> = allowed_cpus.iter().copied().collect();
                ids.retain(|id| allowed_set.contains(id));
            }
            if ids.is_empty() {
                let msg = format!("cpu_pool '{spec}' has no CPUs permitted by OS affinity");
                eprintln!("[ration] warning: {msg}");
                config_errors.push(msg);
                return Vec::new();
            }
            ids
        }
        Err(e) => {
            let msg = format!("invalid cpu_pool '{spec}': {e}");
            eprintln!("[ration] warning: {msg}");
            config_errors.push(msg);
            Vec::new()
        }
    }
}

fn validate_ssh_target(target: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err("SSH host target cannot be empty".to_string());
    }
    if target.starts_with('-') {
        return Err(format!(
            "invalid SSH host '{target}': host target cannot start with '-'"
        ));
    }
    if target.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "invalid SSH host '{target}': host target cannot contain whitespace or control characters"
        ));
    }
    Ok(())
}

pub fn home_dir() -> PathBuf {
    if let Some(h) = env_non_empty("HOME") {
        return PathBuf::from(h);
    }
    if let Some(h) = sys::passwd_home_dir() {
        return h;
    }
    PathBuf::from(format!("/tmp/rationd-{}", sys::current_euid()))
}

pub(crate) fn absolutize_path(p: PathBuf) -> PathBuf {
    let full = if p.is_relative() {
        std::env::current_dir().map(|cwd| cwd.join(&p)).unwrap_or(p)
    } else {
        p
    };
    let mut norm = PathBuf::new();
    for comp in full.components() {
        if comp != std::path::Component::CurDir {
            norm.push(comp.as_os_str());
        }
    }
    if norm.as_os_str().is_empty() {
        full
    } else {
        norm
    }
}

fn default_config_path() -> PathBuf {
    if let Some(p) = env_non_empty("RATION_CONFIG") {
        return absolutize_path(PathBuf::from(p));
    }
    if let Some(xdg) = env_non_empty("XDG_CONFIG_HOME") {
        return absolutize_path(PathBuf::from(xdg))
            .join("rationd")
            .join("config.json");
    }
    home_dir()
        .join(".config")
        .join("rationd")
        .join("config.json")
}

#[derive(Debug, PartialEq, Eq)]
struct StatePaths {
    socket_path: PathBuf,
    owns_socket_dir: bool,
    lock_path: PathBuf,
    logs_dir: PathBuf,
    next_id_path: PathBuf,
    daemon_log_path: PathBuf,
    admin_token_path: PathBuf,
}

struct PathInputs<'a> {
    is_linux: bool,
    euid: u32,
    hostname: &'a str,
    home: &'a Path,
    explicit_state_dir: Option<PathBuf>,
    explicit_socket: Option<PathBuf>,
    xdg_state_home: Option<PathBuf>,
    xdg_cache_home: Option<PathBuf>,
}

fn resolve_state_paths(in_: PathInputs<'_>) -> StatePaths {
    if let Some(state_root) = in_.explicit_state_dir {
        let socket_path = in_
            .explicit_socket
            .unwrap_or_else(|| state_root.join("rationd.sock"));
        let owns_socket_dir = socket_path.parent() == Some(state_root.as_path());
        return StatePaths {
            socket_path,
            owns_socket_dir,
            lock_path: state_root.join("daemon.lock"),
            logs_dir: state_root.join("logs"),
            next_id_path: state_root.join("next_id"),
            daemon_log_path: state_root.join("daemon.log"),
            admin_token_path: state_root.join("admin.token"),
        };
    }

    if let Some(socket_path) = in_.explicit_socket {
        // Place companion state in a sibling `<socket>.state` directory so separate sockets in
        // one directory stay isolated and ration never adopts or chmods the socket's parent dir.
        let mut state_root_os = socket_path.as_os_str().to_os_string();
        state_root_os.push(".state");
        let state_root = PathBuf::from(state_root_os);
        return StatePaths {
            socket_path,
            owns_socket_dir: false,
            lock_path: state_root.join("daemon.lock"),
            logs_dir: state_root.join("logs"),
            next_id_path: state_root.join("next_id"),
            daemon_log_path: state_root.join("daemon.log"),
            admin_token_path: state_root.join("admin.token"),
        };
    }

    if in_.is_linux {
        // Keep socket/lock in local `/tmp/rationd-<euid>` so logind logout cleanup does not unlink
        // them, while storing logs, next_id, daemon.log, and admin.token per hostname (NFS home dirs are shared).
        let runtime_dir = PathBuf::from(format!("/tmp/rationd-{}", in_.euid));
        let state_base = in_
            .xdg_state_home
            .unwrap_or_else(|| in_.home.join(".local").join("state"));
        let state_dir = state_base.join("rationd").join(in_.hostname);
        StatePaths {
            socket_path: runtime_dir.join("rationd.sock"),
            owns_socket_dir: true,
            lock_path: runtime_dir.join("daemon.lock"),
            logs_dir: state_dir.join("logs"),
            next_id_path: state_dir.join("next_id"),
            daemon_log_path: state_dir.join("daemon.log"),
            admin_token_path: state_dir.join("admin.token"),
        }
    } else {
        let state_root = in_
            .xdg_cache_home
            .map(|c| c.join("rationd"))
            .unwrap_or_else(|| in_.home.join(".cache").join("rationd"));
        StatePaths {
            socket_path: state_root.join("rationd.sock"),
            owns_socket_dir: true,
            lock_path: state_root.join("daemon.lock"),
            logs_dir: state_root.join("logs"),
            next_id_path: state_root.join("next_id"),
            daemon_log_path: state_root.join("daemon.log"),
            admin_token_path: state_root.join("admin.token"),
        }
    }
}

fn resolve_config_write_target(path: &Path) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(path)
            .map_err(|e| format!("failed to resolve config symlink {}: {e}", path.display())),
        Ok(_) => Ok(path.to_path_buf()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(e) => Err(format!("failed to inspect {}: {e}", path.display())),
    }
}

fn write_config_atomic(
    target: &Path,
    bytes: &[u8],
    existing_perms: Option<fs::Permissions>,
) -> Result<(), String> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = match target.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
            parent
        }
        None => Path::new("."),
    };
    let fname = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let pid = std::process::id();

    let (tmp_path, mut file) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{fname}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!("failed to write {}: {e}", target.display()));
            }
        }
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Some(perms) = existing_perms {
            let _ = file.set_permissions(perms);
        }
        drop(file);
        fs::rename(&tmp_path, target)
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to save {}: {e}", target.display()));
    }
    Ok(())
}

/// Update `max_cpus` and/or `max_mem` in `config.json` (or remove both on `reset`),
/// preserving all other keys and resolving symlinks so symlinked dotfiles stay intact.
/// Returns the previous raw file contents (if any) so callers can roll back on race.
pub fn persist_budget(
    path: &Path,
    max_cpus: Option<u32>,
    max_mem_mb: Option<u64>,
    reset: bool,
) -> Result<Option<Vec<u8>>, String> {
    if !reset && max_cpus.is_none() && max_mem_mb.is_none() {
        return Ok(None);
    }

    let target = resolve_config_write_target(path)?;
    let (prev_bytes, existing_perms, mut map) = match fs::read(&target) {
        Ok(bytes) => {
            let perms = fs::metadata(&target).ok().map(|m| m.permissions());
            let val: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|e| format!("cannot update {}: invalid JSON ({e})", target.display()))?;
            let map = match val {
                serde_json::Value::Object(m) => m,
                _ => {
                    return Err(format!(
                        "cannot update {}: expected a JSON object",
                        target.display()
                    ));
                }
            };
            (Some(bytes), perms, map)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if reset {
                return Ok(None);
            }
            (None, None, serde_json::Map::new())
        }
        Err(e) => {
            return Err(format!("failed to read {}: {e}", target.display()));
        }
    };

    if reset {
        map.remove("max_cpus");
        map.remove("max_mem");
    } else {
        if let Some(c) = max_cpus {
            map.insert("max_cpus".to_string(), serde_json::Value::from(c));
        }
        if let Some(m) = max_mem_mb {
            map.insert(
                "max_mem".to_string(),
                serde_json::Value::from(format_mem_mb_exact(m)),
            );
        }
    }

    let mut out = serde_json::to_string_pretty(&serde_json::Value::Object(map))
        .map_err(|e| format!("failed to serialize config: {e}"))?;
    out.push('\n');
    write_config_atomic(&target, out.as_bytes(), existing_perms)?;
    Ok(prev_bytes)
}

pub fn restore_config_bytes(path: &Path, prev_bytes: Option<Vec<u8>>) {
    let Ok(target) = resolve_config_write_target(path) else {
        return;
    };
    match prev_bytes {
        Some(bytes) => {
            let perms = fs::metadata(&target).ok().map(|m| m.permissions());
            let _ = write_config_atomic(&target, &bytes, perms);
        }
        None => {
            let _ = fs::remove_file(&target);
        }
    }
}

fn load_config_file(path: &Path, config_errors: &mut Vec<String>) -> ConfigFile {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ConfigFile::default(),
        Err(e) => {
            let msg = format!("failed to read {}: {e}", path.display());
            eprintln!("[ration] warning: {msg}");
            config_errors.push(msg);
            return ConfigFile::default();
        }
    };
    match serde_json::from_slice::<ConfigFile>(&bytes) {
        Ok(cfg) => {
            for key in cfg.unknown.keys() {
                eprintln!(
                    "[ration] warning: unknown key '{key}' in {} (ignoring)",
                    path.display()
                );
            }
            cfg
        }
        Err(e) => {
            let msg = format!("failed to parse {}: {e}", path.display());
            eprintln!("[ration] warning: {msg}");
            config_errors.push(msg);
            ConfigFile::default()
        }
    }
}

pub(crate) fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_u32(name: &str) -> Option<u32> {
    let raw = env_non_empty(name)?;
    match raw.parse() {
        Ok(v) => Some(v),
        Err(_) => {
            eprintln!("[ration] warning: invalid {name} '{raw}' (ignoring)");
            None
        }
    }
}

fn env_u64(name: &str) -> Option<u64> {
    let raw = env_non_empty(name)?;
    match raw.parse() {
        Ok(v) => Some(v),
        Err(_) => {
            eprintln!("[ration] warning: invalid {name} '{raw}' (ignoring)");
            None
        }
    }
}

pub(crate) fn env_duration_secs(name: &str) -> Option<u64> {
    let raw = env_non_empty(name)?;
    match parse_duration_secs(&raw) {
        Ok(v) => Some(v),
        Err(_) => {
            eprintln!("[ration] warning: invalid {name} '{raw}' (ignoring)");
            None
        }
    }
}

pub(crate) fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Resolve whether Linux CPU limits are enabled for a job: `RATION_CPU_QUOTA` from `--env`, then
/// from the job's environment, then `config_default`.
pub(crate) fn resolve_cpu_quota_enabled(
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
    config_default: bool,
) -> bool {
    const KEY: &str = "RATION_CPU_QUOTA";
    let raw = set_env.get(KEY).cloned().or_else(|| match env {
        Some(env) => env.get(KEY).cloned(),
        None => std::env::var(KEY).ok(),
    });
    raw.as_deref()
        .and_then(parse_bool)
        .unwrap_or(config_default)
}

pub(crate) fn env_is_truthy(name: &str) -> bool {
    let Some(raw) = env_non_empty(name) else {
        return false;
    };
    !matches!(
        raw.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Parse human-readable memory sizes into MiB (e.g. `"512M"`, `"8G"`, `"1.5G"`, `"4096"`, `"1T"`).
pub fn parse_mem_mb(spec: &str) -> Result<u64, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("empty memory size".to_string());
    }
    let split_idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num_s, unit_s) = s.split_at(split_idx);
    let val: f64 = num_s
        .parse()
        .map_err(|_| format!("invalid memory number '{num_s}' in '{spec}'"))?;
    if !val.is_finite() || val <= 0.0 {
        return Err(format!("memory size must be > 0 in '{spec}'"));
    }
    let mult_mb: f64 = match unit_s.trim().to_ascii_lowercase().as_str() {
        "" | "m" | "mb" | "mib" => 1.0,
        "g" | "gb" | "gib" => 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0,
        "k" | "kb" | "kib" => 1.0 / 1024.0,
        other => {
            return Err(format!(
                "unknown memory unit '{other}' in '{spec}' (expected M, G, T, or MiB)"
            ));
        }
    };
    let mb_f = (val * mult_mb).ceil();
    if !mb_f.is_finite() || mb_f > MAX_MEM_MB as f64 {
        return Err(format!("memory size '{spec}' is too large"));
    }
    Ok((mb_f as u64).max(1))
}

fn split_duration_segment(rest: &str) -> Option<(&str, &str, &str)> {
    let num_end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let num_s = &rest[..num_end];
    if num_s.is_empty()
        || !num_s.as_bytes()[0].is_ascii_digit()
        || num_s.ends_with('.')
        || num_s.bytes().filter(|&b| b == b'.').count() > 1
    {
        return None;
    }
    let after_num = rest[num_end..].trim_start();
    let unit_end = after_num
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(after_num.len());
    Some((
        num_s,
        &after_num[..unit_end],
        after_num[unit_end..].trim_start(),
    ))
}

/// Parse a duration in seconds: plain non-negative integer seconds (`"0"`, `"300"`) or
/// human-readable units (`"30s"`, `"15m"`, `"1.5h"`, `"1h30m"`, `"2m 30s"`, `"1d"`).
pub fn parse_duration_secs(spec: &str) -> Result<u64, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("empty duration".to_string());
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let secs: u64 = s
            .parse()
            .map_err(|_| format!("duration '{spec}' is too large"))?;
        if secs > MAX_DURATION_SECS {
            return Err(format!("duration '{spec}' is too large"));
        }
        return Ok(secs);
    }

    let mut rest = s;
    let mut total: u64 = 0;

    while !rest.is_empty() {
        let Some((num_s, unit_s, next_rest)) = split_duration_segment(rest) else {
            return Err(format!(
                "invalid duration '{spec}' (expected seconds or units like 30s, 15m, 1h30m)"
            ));
        };
        if unit_s.is_empty() {
            return Err(format!(
                "missing unit after '{num_s}' in duration '{spec}' (expected s, m, h, or d)"
            ));
        }

        let mult: u64 = match unit_s.to_ascii_lowercase().as_str() {
            "s" | "sec" | "secs" => 1,
            "m" | "min" | "mins" => 60,
            "h" | "hr" | "hrs" => 3600,
            "d" | "day" | "days" => 86_400,
            other => {
                return Err(format!(
                    "unknown duration unit '{other}' in '{spec}' (expected s, m, h, or d)"
                ));
            }
        };

        let seg_secs: u64 = if num_s.contains('.') {
            let val: f64 = num_s
                .parse()
                .map_err(|_| format!("invalid duration number '{num_s}' in '{spec}'"))?;
            let secs_f = (val * mult as f64).ceil();
            if !secs_f.is_finite() || secs_f > MAX_DURATION_SECS as f64 {
                return Err(format!("duration '{spec}' is too large"));
            }
            secs_f as u64
        } else {
            let val: u64 = num_s
                .parse()
                .map_err(|_| format!("duration '{spec}' is too large"))?;
            val.checked_mul(mult)
                .filter(|&v| v <= MAX_DURATION_SECS)
                .ok_or_else(|| format!("duration '{spec}' is too large"))?
        };

        total = total
            .checked_add(seg_secs)
            .filter(|&v| v <= MAX_DURATION_SECS)
            .ok_or_else(|| format!("duration '{spec}' is too large"))?;
        rest = next_rest;
    }

    Ok(total)
}

/// Parse a positive watch interval in seconds (supports floats like `"0.5"` and units like `"500ms"`, `"2s"`, `"1m"`).
pub fn parse_watch_interval_secs(spec: &str) -> Result<f64, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("empty duration".to_string());
    }
    if let Ok(secs) = s.parse::<f64>() {
        return if secs.is_finite() && secs > 0.0 {
            Ok(secs)
        } else {
            Err("duration must be > 0".to_string())
        };
    }

    let mut rest = s;
    let mut total = 0.0_f64;
    while !rest.is_empty() {
        let Some((num_s, unit_s, next_rest)) = split_duration_segment(rest) else {
            return Err(format!("invalid duration '{spec}'"));
        };
        let val: f64 = num_s
            .parse()
            .map_err(|_| format!("invalid duration '{spec}'"))?;
        let mult = match unit_s.to_ascii_lowercase().as_str() {
            "ms" => 0.001,
            "s" | "sec" | "secs" => 1.0,
            "m" | "min" | "mins" => 60.0,
            "h" | "hr" | "hrs" => 3600.0,
            _ => return Err(format!("invalid duration '{spec}'")),
        };
        total += val * mult;
        if !total.is_finite() {
            return Err(format!("duration '{spec}' is too large"));
        }
        rest = next_rest;
    }
    if total > 0.0 {
        Ok(total)
    } else {
        Err(format!("invalid duration '{spec}'"))
    }
}

pub fn format_mem_mb(mb: u64) -> String {
    if mb >= 1024 {
        let gb = format!("{:.1}", mb as f64 / 1024.0);
        format!("{}G", gb.strip_suffix(".0").unwrap_or(&gb))
    } else {
        format!("{mb}M")
    }
}

/// Format MiB as a size string that `parse_mem_mb` parses back to the exact same value.
pub fn format_mem_mb_exact(mb: u64) -> String {
    if mb >= 1024 && mb.is_multiple_of(1024) {
        format!("{}G", mb / 1024)
    } else {
        format!("{mb}M")
    }
}

fn serialize_mem_mb_exact<S: serde::Serializer>(
    val: &Option<u64>,
    ser: S,
) -> Result<S::Ok, S::Error> {
    val.map(format_mem_mb_exact).serialize(ser)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_memory_sizes() {
        assert_eq!(parse_mem_mb("512M").unwrap(), 512);
        assert_eq!(parse_mem_mb("8G").unwrap(), 8192);
        assert_eq!(parse_mem_mb("8GiB").unwrap(), 8192);
        assert_eq!(parse_mem_mb("1.5G").unwrap(), 1536);
        assert_eq!(parse_mem_mb("2048").unwrap(), 2048);
        assert_eq!(parse_mem_mb("1T").unwrap(), 1024 * 1024);
        assert!(parse_mem_mb("0G").is_err());
        assert!(parse_mem_mb("8X").is_err());
        assert!(parse_mem_mb("1e30T").is_err());

        assert_eq!(format_mem_mb(512), "512M");
        assert_eq!(format_mem_mb(8192), "8G");
        assert_eq!(format_mem_mb(1536), "1.5G");
        assert_eq!(format_mem_mb(1_547_289), "1511G");

        for mb in [1, 512, 1536, 8192, 13107] {
            let s = format_mem_mb_exact(mb);
            assert_eq!(parse_mem_mb(&s).unwrap(), mb, "s={s}");
        }
    }

    #[test]
    fn validates_ssh_targets() {
        assert!(validate_ssh_target("dev-server").is_ok());
        assert!(validate_ssh_target("user@10.0.0.5").is_ok());
        assert!(validate_ssh_target("-oProxyCommand=id").is_err());
        assert!(validate_ssh_target("host with space").is_err());
        assert!(validate_ssh_target("").is_err());
    }

    #[test]
    fn resolves_state_paths_for_linux_macos_and_overrides() {
        let base = || PathInputs {
            is_linux: true,
            euid: 1000,
            hostname: "node01",
            home: Path::new("/home/alice"),
            explicit_state_dir: None,
            explicit_socket: None,
            xdg_state_home: None,
            xdg_cache_home: None,
        };

        // Linux default split: socket/lock in /tmp/rationd-<uid>, persistent state per host.
        assert_eq!(
            resolve_state_paths(base()),
            StatePaths {
                socket_path: PathBuf::from("/tmp/rationd-1000/rationd.sock"),
                owns_socket_dir: true,
                lock_path: PathBuf::from("/tmp/rationd-1000/daemon.lock"),
                logs_dir: PathBuf::from("/home/alice/.local/state/rationd/node01/logs"),
                next_id_path: PathBuf::from("/home/alice/.local/state/rationd/node01/next_id"),
                daemon_log_path: PathBuf::from(
                    "/home/alice/.local/state/rationd/node01/daemon.log"
                ),
                admin_token_path: PathBuf::from(
                    "/home/alice/.local/state/rationd/node01/admin.token"
                ),
            }
        );

        // macOS keeps everything under ~/.cache/rationd.
        assert_eq!(
            resolve_state_paths(PathInputs {
                is_linux: false,
                ..base()
            }),
            StatePaths {
                socket_path: PathBuf::from("/home/alice/.cache/rationd/rationd.sock"),
                owns_socket_dir: true,
                lock_path: PathBuf::from("/home/alice/.cache/rationd/daemon.lock"),
                logs_dir: PathBuf::from("/home/alice/.cache/rationd/logs"),
                next_id_path: PathBuf::from("/home/alice/.cache/rationd/next_id"),
                daemon_log_path: PathBuf::from("/home/alice/.cache/rationd/daemon.log"),
                admin_token_path: PathBuf::from("/home/alice/.cache/rationd/admin.token"),
            }
        );

        // Explicit RATION_STATE_DIR keeps all files together.
        assert_eq!(
            resolve_state_paths(PathInputs {
                explicit_state_dir: Some(PathBuf::from("/scratch/s")),
                ..base()
            }),
            StatePaths {
                socket_path: PathBuf::from("/scratch/s/rationd.sock"),
                owns_socket_dir: true,
                lock_path: PathBuf::from("/scratch/s/daemon.lock"),
                logs_dir: PathBuf::from("/scratch/s/logs"),
                next_id_path: PathBuf::from("/scratch/s/next_id"),
                daemon_log_path: PathBuf::from("/scratch/s/daemon.log"),
                admin_token_path: PathBuf::from("/scratch/s/admin.token"),
            }
        );

        // Explicit RATION_STATE_DIR with a socket in another directory does not own the socket dir.
        assert_eq!(
            resolve_state_paths(PathInputs {
                explicit_state_dir: Some(PathBuf::from("/scratch/s")),
                explicit_socket: Some(PathBuf::from("/custom/my.sock")),
                ..base()
            }),
            StatePaths {
                socket_path: PathBuf::from("/custom/my.sock"),
                owns_socket_dir: false,
                lock_path: PathBuf::from("/scratch/s/daemon.lock"),
                logs_dir: PathBuf::from("/scratch/s/logs"),
                next_id_path: PathBuf::from("/scratch/s/next_id"),
                daemon_log_path: PathBuf::from("/scratch/s/daemon.log"),
                admin_token_path: PathBuf::from("/scratch/s/admin.token"),
            }
        );

        // Explicit RATION_SOCKET alone places companion state in a sibling `<socket>.state` dir.
        assert_eq!(
            resolve_state_paths(PathInputs {
                explicit_socket: Some(PathBuf::from("/custom/my.sock")),
                ..base()
            }),
            StatePaths {
                socket_path: PathBuf::from("/custom/my.sock"),
                owns_socket_dir: false,
                lock_path: PathBuf::from("/custom/my.sock.state/daemon.lock"),
                logs_dir: PathBuf::from("/custom/my.sock.state/logs"),
                next_id_path: PathBuf::from("/custom/my.sock.state/next_id"),
                daemon_log_path: PathBuf::from("/custom/my.sock.state/daemon.log"),
                admin_token_path: PathBuf::from("/custom/my.sock.state/admin.token"),
            }
        );
    }

    #[test]
    fn parses_human_and_plain_durations() {
        assert_eq!(parse_duration_secs("0").unwrap(), 0);
        assert_eq!(parse_duration_secs("300").unwrap(), 300);
        assert_eq!(parse_duration_secs("0s").unwrap(), 0);
        assert_eq!(parse_duration_secs("30s").unwrap(), 30);
        assert_eq!(parse_duration_secs("30secs").unwrap(), 30);
        assert_eq!(parse_duration_secs("15m").unwrap(), 900);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
        assert_eq!(parse_duration_secs("1d").unwrap(), 86_400);
        assert_eq!(parse_duration_secs("1h30m").unwrap(), 5400);
        assert_eq!(parse_duration_secs("1H 30M 15S").unwrap(), 5415);
        assert_eq!(parse_duration_secs("1.5h").unwrap(), 5400);
        assert_eq!(parse_duration_secs("0.5m").unwrap(), 30);
        assert_eq!(parse_duration_secs("0.1s").unwrap(), 1);

        for bad in [
            "",
            "   ",
            "-5",
            "-5s",
            "1h30",
            "5x",
            "500ms",
            "s",
            "1.h",
            ".5m",
            "1.2.3m",
            "999999999999d",
            "notanumber",
        ] {
            assert!(
                parse_duration_secs(bad).is_err(),
                "expected err for {bad:?}"
            );
        }

        assert!((parse_watch_interval_secs("0.5").unwrap() - 0.5).abs() < 1e-9);
        assert!((parse_watch_interval_secs("500ms").unwrap() - 0.5).abs() < 1e-9);
        assert!((parse_watch_interval_secs("2s").unwrap() - 2.0).abs() < 1e-9);
        assert!((parse_watch_interval_secs("1m30s").unwrap() - 90.0).abs() < 1e-9);
        for bad in ["", "0", "0s", "-1", "a", "1m30"] {
            assert!(
                parse_watch_interval_secs(bad).is_err(),
                "expected watch err for {bad:?}"
            );
        }
    }

    #[test]
    fn persist_budget_preserves_keys_follows_symlinks_and_resets_cleanly() {
        let root = std::env::temp_dir().join(format!(
            "rationd-persist-budget-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Reset on nonexistent config does not create an empty file.
        let fresh = root.join("nested/config.json");
        assert_eq!(persist_budget(&fresh, None, None, true).unwrap(), None);
        assert!(!fresh.exists());

        // Setting budget creates parent dirs and writes max_cpus & max_mem.
        assert_eq!(
            persist_budget(&fresh, Some(6), Some(16384), false).unwrap(),
            None
        );
        let parsed: serde_json::Value = serde_json::from_slice(&fs::read(&fresh).unwrap()).unwrap();
        assert_eq!(parsed["max_cpus"], 6);
        assert_eq!(parsed["max_mem"], "16G");

        // Preserves other keys (including hosts and unknown keys) when updating and resetting.
        let real = root.join("dotfiles/config.json");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::write(
            &real,
            r#"{"default_cpus":2,"hosts":{"devbox":{"ssh_target":"devbox"}},"custom":true}"#,
        )
        .unwrap();
        let link = root.join("config-link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        persist_budget(&link, Some(8), Some(32768), false).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let after_set: serde_json::Value =
            serde_json::from_slice(&fs::read(&real).unwrap()).unwrap();
        assert_eq!(after_set["max_cpus"], 8);
        assert_eq!(after_set["max_mem"], "32G");
        assert_eq!(after_set["default_cpus"], 2);
        assert_eq!(after_set["hosts"]["devbox"]["ssh_target"], "devbox");
        assert_eq!(after_set["custom"], true);

        // Reset removes only max_cpus and max_mem.
        persist_budget(&link, None, None, true).unwrap();
        let after_reset: serde_json::Value =
            serde_json::from_slice(&fs::read(&real).unwrap()).unwrap();
        assert!(after_reset.get("max_cpus").is_none());
        assert!(after_reset.get("max_mem").is_none());
        assert_eq!(after_reset["default_cpus"], 2);
        assert_eq!(after_reset["hosts"]["devbox"]["ssh_target"], "devbox");

        // Malformed JSON is rejected without clobbering the file.
        let bad = root.join("bad.json");
        fs::write(&bad, "{not valid json").unwrap();
        assert!(persist_budget(&bad, Some(4), None, false).is_err());
        assert_eq!(fs::read_to_string(&bad).unwrap(), "{not valid json");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cpu_pool_is_opt_in_on_linux_and_validates_explicit_lists() {
        let allowed = vec![8, 9, 10, 11, 8];
        let present: Vec<u32> = (0..16).collect();

        // Default (unset) and opt-out tokens leave cpu_pool unpinned on Linux without errors.
        let mut errs = Vec::new();
        assert_eq!(
            resolve_cpu_pool_ids(true, None, &allowed, &present, &mut errs),
            Vec::<u32>::new()
        );
        for opt_out in ["none", "NONE", " off ", "", "   "] {
            assert_eq!(
                resolve_cpu_pool_ids(true, Some(opt_out), &allowed, &present, &mut errs),
                Vec::<u32>::new(),
                "expected opt-out for '{opt_out}'"
            );
        }
        assert!(errs.is_empty());

        // "auto" fails like any other invalid CPU list.
        assert_eq!(
            resolve_cpu_pool_ids(true, Some("auto"), &allowed, &present, &mut errs),
            Vec::<u32>::new()
        );
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("invalid cpu_pool 'auto'"));

        // Non-Linux (macOS) always keeps cpu_pool empty without errors.
        let mut mac_errs = Vec::new();
        for raw in [None, Some("auto"), Some("0-7")] {
            assert_eq!(
                resolve_cpu_pool_ids(false, raw, &allowed, &present, &mut mac_errs),
                Vec::<u32>::new()
            );
        }
        assert!(mac_errs.is_empty());

        // Explicit cpulist intersects with allowed_cpus, errors when none are allowed, and rejects
        // any out-of-range CPU even in partially valid lists (`"8,999"`).
        let mut exp_errs = Vec::new();
        assert_eq!(
            resolve_cpu_pool_ids(true, Some("0-9"), &allowed, &present, &mut exp_errs),
            vec![8, 9]
        );
        assert!(exp_errs.is_empty());
        assert_eq!(
            resolve_cpu_pool_ids(true, Some("0-3"), &allowed, &present, &mut exp_errs),
            Vec::<u32>::new()
        );
        assert_eq!(exp_errs.len(), 1);
        assert!(exp_errs[0].contains("no CPUs permitted by OS affinity"));
        assert_eq!(
            resolve_cpu_pool_ids(true, Some("8,999"), &allowed, &present, &mut exp_errs),
            Vec::<u32>::new()
        );
        assert_eq!(exp_errs.len(), 2);
        assert!(exp_errs[1].contains("999"));
        assert_eq!(
            resolve_cpu_pool_ids(true, Some("999"), &allowed, &present, &mut exp_errs),
            Vec::<u32>::new()
        );
        assert_eq!(exp_errs.len(), 3);
    }
}
