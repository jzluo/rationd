use serde::{Deserialize, Serialize};
use std::ffi::CString;
#[cfg(target_os = "macos")]
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareInfo {
    pub os: String,
    pub arch: String,
    pub total_cpus: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perflevel0_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perflevel0_cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perflevel1_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perflevel1_cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numa_nodes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_cpus_list: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_mem_mb: Option<u64>,
}

impl HardwareInfo {
    pub fn detect() -> Self {
        let allowed = detect_allowed_cpus();
        let avail = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1)
            .max(1);
        // Honor both OS affinity masks and container cgroup CPU quotas (`available_parallelism`).
        let total_cpus = if !allowed.is_empty() {
            (allowed.len() as u32).min(avail).max(1)
        } else {
            avail
        };

        #[cfg(target_os = "macos")]
        let (p0_name, p0_cpus, p1_name, p1_cpus, numa_nodes, total_mem_mb) = (
            sysctl_string("hw.perflevel0.name"),
            sysctl_int::<u32>("hw.perflevel0.physicalcpu"),
            sysctl_string("hw.perflevel1.name"),
            sysctl_int::<u32>("hw.perflevel1.physicalcpu"),
            None,
            sysctl_int::<u64>("hw.memsize").map(|b| b / (1024 * 1024)),
        );

        #[cfg(target_os = "linux")]
        let (p0_name, p0_cpus, p1_name, p1_cpus, numa_nodes, total_mem_mb) = (
            None,
            None,
            None,
            None,
            detect_linux_numa_nodes(),
            detect_linux_mem_mb(),
        );

        let allowed_cpus_list = if allowed.is_empty() {
            None
        } else {
            Some(crate::cpuset::format_cpulist(&allowed))
        };

        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            total_cpus,
            perflevel0_name: p0_name,
            perflevel0_cpus: p0_cpus,
            perflevel1_name: p1_name,
            perflevel1_cpus: p1_cpus,
            numa_nodes,
            allowed_cpus_list,
            total_mem_mb,
        }
    }
}

#[cfg(target_os = "macos")]
fn sysctl_int<T: Default>(name: &str) -> Option<T> {
    let cname = CString::new(name).ok()?;
    let mut val = T::default();
    let mut size = std::mem::size_of::<T>();
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            (&mut val as *mut T).cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && size == std::mem::size_of::<T>() {
        Some(val)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn sysctl_string(name: &str) -> Option<String> {
    let cname = CString::new(name).ok()?;
    let mut size: usize = 0;
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(size);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).ok()
}

pub fn current_euid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn check_socket_path_len(path: &Path) -> Result<(), String> {
    let limit =
        std::mem::size_of_val(&unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path) - 1;
    let len = path.as_os_str().as_bytes().len();
    if len > limit {
        return Err(format!(
            "socket path {} is {len} bytes; the limit is {limit}. Set RATION_SOCKET to a shorter path in a directory you own",
            path.display()
        ));
    }
    Ok(())
}

pub fn passwd_home_dir() -> Option<PathBuf> {
    let uid = current_euid();
    let mut buf = vec![0u8; 4096];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            &mut result,
        )
    };
    if rc == 0 && !result.is_null() && !pwd.pw_dir.is_null() {
        let cstr = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
        if let Ok(s) = cstr.to_str()
            && !s.is_empty()
        {
            return Some(PathBuf::from(s));
        }
    }
    None
}

/// Create a directory (if missing), verify it is owned by current EUID (not a symlink hijack),
/// and enforce `0o700` permissions.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    ensure_dir(path, true)
}

/// Create a directory with mode `0o700` if missing; if it already exists, verify it is a
/// directory owned by the current EUID without modifying its permissions.
pub fn ensure_owned_dir(path: &Path) -> io::Result<()> {
    ensure_dir(path, false)
}

fn ensure_dir(path: &Path, enforce_private: bool) -> io::Result<()> {
    if path.as_os_str().is_empty() || path == Path::new(".") {
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)?;
    }
    if !path.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", path.display()),
        ));
    }
    let me = current_euid();
    if meta.uid() != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to use {} owned by uid {} (expected {})",
                path.display(),
                meta.uid(),
                me
            ),
        ));
    }
    if enforce_private {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn chmod_private_file(path: &Path) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

pub fn create_private_file(path: &Path, append: bool) -> io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).mode(0o600);
    if append {
        opts.append(true);
    } else {
        opts.truncate(true);
    }
    let file = opts.open(path)?;
    chmod_private_file(path);
    Ok(file)
}

/// Query the effective UID of the peer connected to a Unix domain socket.
#[cfg(target_os = "linux")]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

#[cfg(target_os = "macos")]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(euid)
}

/// The peer's pid as this process sees it, where the platform reports one. It differs from the
/// pid the peer reports about itself when the peer is in another PID namespace.
#[cfg(target_os = "linux")]
pub fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.pid as u32)
}

#[cfg(target_os = "macos")]
pub fn peer_pid(stream: &UnixStream) -> Option<u32> {
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERPID: libc::c_int = 0x002;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            SOL_LOCAL,
            LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast::<libc::c_void>(),
            &mut len,
        )
    };
    (rc == 0 && pid > 0).then_some(pid as u32)
}

/// Generate a 128-bit random lowercase hex token from `/dev/urandom`.
pub fn generate_random_hex_token() -> io::Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let mut f = File::open("/dev/urandom")?;
    f.read_exact(&mut bytes)?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..len])
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    "unknown".to_string()
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Filesystem identity of a path (device and inode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    dev: u64,
    ino: u64,
}

pub fn file_id(path: &Path) -> io::Result<FileId> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(FileId {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

/// File identity for detecting executable replacement (both atomic rename and in-place overwrite).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExeId {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

pub fn exe_id(path: &Path) -> io::Result<ExeId> {
    let meta = std::fs::metadata(path)?;
    Ok(ExeId {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.size(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    })
}

/// For Homebrew installs (`<prefix>/Cellar/<formula>/<ver>/bin/<exe>`), return the unversioned
/// `<prefix>/opt/<formula>/bin/<exe>` (or `<prefix>/bin/<exe>`) link when it resolves to
/// `canon_exe`, so upgrades that delete old Cellar directories do not leave stale paths behind.
pub fn stable_exe_path(canon_exe: &Path) -> PathBuf {
    for cand in homebrew_stable_candidates(canon_exe) {
        if std::fs::canonicalize(&cand).ok().as_deref() == Some(canon_exe) {
            return cand;
        }
    }
    canon_exe.to_path_buf()
}

/// Resolve a live executable path from `current_exe()`, staying on unversioned Homebrew links
/// when available and falling back to them if `exe` was a Cellar binary deleted mid-upgrade.
#[cfg(target_os = "macos")]
pub fn resolve_live_exe(exe: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(exe) {
        return stable_exe_path(&canon);
    }
    for cand in homebrew_stable_candidates(exe) {
        if is_executable(&cand) {
            return cand;
        }
    }
    exe.to_path_buf()
}

fn homebrew_stable_candidates(path: &Path) -> Vec<PathBuf> {
    let Some((prefix, formula, exe_name)) = homebrew_cellar_parts(path) else {
        return Vec::new();
    };
    vec![
        prefix.join("opt").join(formula).join("bin").join(exe_name),
        prefix.join("bin").join(exe_name),
    ]
}

fn homebrew_cellar_parts(path: &Path) -> Option<(&Path, &std::ffi::OsStr, &std::ffi::OsStr)> {
    let exe_name = path.file_name()?;
    let bin_dir = path.parent()?;
    if bin_dir.file_name().and_then(|n| n.to_str()) != Some("bin") {
        return None;
    }
    let version_dir = bin_dir.parent()?;
    let formula_dir = version_dir.parent()?;
    let formula = formula_dir.file_name()?;
    let cellar_dir = formula_dir.parent()?;
    if cellar_dir.file_name().and_then(|n| n.to_str()) != Some("Cellar") {
        return None;
    }
    let prefix = cellar_dir.parent()?;
    Some((prefix, formula, exe_name))
}

/// Exclusive advisory file lock via `flock(2)`. Retries on `EINTR`; released automatically on drop.
pub struct FileLock {
    file: File,
}

impl FileLock {
    pub fn lock_exclusive(path: &Path) -> io::Result<Self> {
        Self::acquire(path, true).map(|opt| opt.unwrap())
    }

    pub fn try_lock_exclusive(path: &Path) -> io::Result<Option<Self>> {
        Self::acquire(path, false)
    }

    pub fn file_id(&self) -> io::Result<FileId> {
        let meta = self.file.metadata()?;
        Ok(FileId {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    fn acquire(path: &Path, blocking: bool) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            ensure_private_dir(parent)?;
        }
        let op = if blocking {
            libc::LOCK_EX
        } else {
            libc::LOCK_EX | libc::LOCK_NB
        };
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        chmod_private_file(path);
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
                return Ok(Some(Self { file }));
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if !blocking && err.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(err);
        }
    }
}

pub fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(target_os = "macos")]
pub fn exec_with_qos(args: &[OsString]) -> i32 {
    const POSIX_SPAWN_SETEXEC: libc::c_short = 0x0040;
    const QOS_CLASS_UTILITY: libc::c_uint = 0x11;
    const QOS_CLASS_BACKGROUND: libc::c_uint = 0x09;

    unsafe extern "C" {
        fn posix_spawnattr_set_qos_class_np(
            attr: *mut libc::posix_spawnattr_t,
            qos_class: libc::c_uint,
        ) -> libc::c_int;
        fn _NSGetEnviron() -> *mut *mut *mut libc::c_char;
    }

    let (Some(qos_arg), Some("--"), Some(prog)) = (
        args.first().and_then(|s| s.to_str()),
        args.get(1).and_then(|s| s.to_str()),
        args.get(2),
    ) else {
        eprintln!("[ration] error: invalid _qos invocation");
        return 2;
    };

    let qos_class = match qos_arg {
        "background" => QOS_CLASS_BACKGROUND,
        "utility" => QOS_CLASS_UTILITY,
        other => {
            eprintln!("[ration] error: unknown qos mode '{other}'");
            return 2;
        }
    };

    let c_args: Vec<CString> = args[2..]
        .iter()
        .map(|a| CString::new(a.as_bytes()).unwrap())
        .collect();
    let mut argv_ptrs: Vec<*mut libc::c_char> =
        c_args.iter().map(|s| s.as_ptr().cast_mut()).collect();
    argv_ptrs.push(std::ptr::null_mut());

    let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
    let qos_rc = unsafe {
        assert_eq!(libc::posix_spawnattr_init(&mut attr), 0);
        assert_eq!(
            libc::posix_spawnattr_setflags(&mut attr, POSIX_SPAWN_SETEXEC),
            0
        );
        posix_spawnattr_set_qos_class_np(&mut attr, qos_class)
    };
    if qos_rc != 0 {
        unsafe { libc::posix_spawnattr_destroy(&mut attr) };
        eprintln!(
            "[ration] error: failed to set QoS '{qos_arg}': {}",
            io::Error::from_raw_os_error(qos_rc)
        );
        return 127;
    }

    // Restore SIGPIPE to default before replacing this process (Rust's runtime ignores SIGPIPE).
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };

    let envp = unsafe { *_NSGetEnviron() } as *const *mut libc::c_char;
    let rc = unsafe {
        libc::posix_spawnp(
            std::ptr::null_mut(),
            c_args[0].as_ptr(),
            std::ptr::null(),
            &attr,
            argv_ptrs.as_ptr(),
            envp,
        )
    };
    unsafe { libc::posix_spawnattr_destroy(&mut attr) };
    let err = io::Error::from_raw_os_error(rc);
    let prog_str = prog.to_string_lossy();
    eprintln!(
        "[ration] error: {}",
        crate::runner::format_spawn_error(Some(&prog_str), false, &err)
    );
    127
}

/// Put child in its own process group, optionally lower CPU priority to at least `min_nice`
/// via `setpriority(2)`, and (on Linux, when `affinity_cpus` is non-empty) pin via `sched_setaffinity(2)`.
pub fn configure_child_process(cmd: &mut Command, affinity_cpus: &[u32], min_nice: Option<i32>) {
    #[cfg(target_os = "linux")]
    let cpus_owned: Vec<u32> = affinity_cpus.to_vec();
    #[cfg(not(target_os = "linux"))]
    let _ = affinity_cpus;

    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(nice_val) = min_nice {
                // Only lower priority (never raise it if already nicer than `nice_val`).
                let cur = libc::getpriority(libc::PRIO_PROCESS, 0);
                let target = cur.max(nice_val);
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, target);
            }
            #[cfg(target_os = "linux")]
            if !cpus_owned.is_empty() {
                apply_linux_affinity(&cpus_owned)?;
            }
            Ok(())
        });
    }
}

/// Bit capacity of `libc::cpu_set_t` (1024 on 64-bit Linux). Use this instead of
/// `libc::CPU_SETSIZE`, which defaults to 128 on `linux-musl` in `libc` 0.2.
#[cfg(target_os = "linux")]
const LINUX_CPU_SET_BITS: usize = std::mem::size_of::<libc::cpu_set_t>() * 8;

#[cfg(target_os = "linux")]
fn cpu_set_to_ids(set: &libc::cpu_set_t) -> Vec<u32> {
    let mut out = Vec::new();
    for cpu in 0..LINUX_CPU_SET_BITS {
        if unsafe { libc::CPU_ISSET(cpu, set) } {
            out.push(cpu as u32);
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn cpu_set_from_ids(cpus: &[u32]) -> (libc::cpu_set_t, usize) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        let mut added = 0usize;
        for &cpu in cpus {
            let idx = cpu as usize;
            if idx < LINUX_CPU_SET_BITS {
                libc::CPU_SET(idx, &mut set);
                added += 1;
            }
        }
        (set, added)
    }
}

/// Detect the CPU IDs currently allowed for this process.
#[cfg(target_os = "linux")]
pub fn detect_allowed_cpus() -> Vec<u32> {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        let rc = libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set);
        if rc != 0 {
            return Vec::new();
        }
        cpu_set_to_ids(&set)
    }
}

#[cfg(not(target_os = "linux"))]
pub fn detect_allowed_cpus() -> Vec<u32> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn apply_linux_affinity(cpus: &[u32]) -> io::Result<()> {
    let (set, added) = cpu_set_from_ids(cpus);
    if added == 0 {
        return Ok(());
    }
    let rc = unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn detect_cpu_topology(cpus: &[u32]) -> Vec<crate::cpuset::CpuTopo> {
    detect_cpu_topology_from(Path::new("/sys/devices/system/cpu"), cpus)
}

#[cfg(not(target_os = "linux"))]
pub fn detect_cpu_topology(_cpus: &[u32]) -> Vec<crate::cpuset::CpuTopo> {
    Vec::new()
}

/// Detect physical-core (SMT sibling) and shared last-level cache (LLC) grouping keys
/// for `cpus` from a Linux `/sys/devices/system/cpu`-shaped directory.
#[cfg(any(target_os = "linux", test))]
fn detect_cpu_topology_from(cpu_root: &Path, cpus: &[u32]) -> Vec<crate::cpuset::CpuTopo> {
    use crate::cpuset::{CpuTopo, UNKNOWN_LLC, parse_cpulist};
    use std::collections::BTreeMap;

    if cpus.is_empty() || !cpu_root.exists() {
        return Vec::new();
    }

    let mut core_cache: BTreeMap<u32, (u32, usize)> = BTreeMap::new();
    let mut llc_cache: BTreeMap<u32, u32> = BTreeMap::new();

    // Pass 1a: discover SMT sibling groups across all pool CPUs without caching failures,
    // so a sibling with readable sysfs fills in one whose files were missing.
    for &cpu in cpus {
        if core_cache.contains_key(&cpu) {
            continue;
        }
        let topo_dir = cpu_root.join(format!("cpu{cpu}/topology"));
        let siblings = std::fs::read_to_string(topo_dir.join("thread_siblings_list"))
            .or_else(|_| std::fs::read_to_string(topo_dir.join("core_cpus_list")))
            .ok()
            .and_then(|s| parse_cpulist(&s).ok())
            .filter(|list| list.contains(&cpu));
        if let Some(list) = siblings {
            let entry = (list[0], list.len());
            for &s in &list {
                core_cache.insert(s, entry);
            }
        }
    }

    // Pass 1b: discover shared multi-core LLCs using finalized sibling counts.
    for &cpu in cpus {
        if llc_cache.contains_key(&cpu) {
            continue;
        }
        let sib_count = core_cache.get(&cpu).map_or(1, |&(_, n)| n);
        let cache_dir = cpu_root.join(format!("cpu{cpu}/cache"));
        let mut best: Option<(u32, Vec<u32>)> = None;
        for idx in 0..16u32 {
            let idx_dir = cache_dir.join(format!("index{idx}"));
            if !idx_dir.exists() {
                break;
            }
            if let Ok(kind) = std::fs::read_to_string(idx_dir.join("type"))
                && kind.trim().eq_ignore_ascii_case("instruction")
            {
                continue;
            }
            let Some(level) = std::fs::read_to_string(idx_dir.join("level"))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            else {
                continue;
            };
            let Some(shared) = std::fs::read_to_string(idx_dir.join("shared_cpu_list"))
                .ok()
                .and_then(|s| parse_cpulist(&s).ok())
                .filter(|list| list.contains(&cpu))
            else {
                continue;
            };
            // Only treat a cache as a shared LLC when it spans multiple physical cores;
            // filtering inside the loop ensures an unshared synthetic L3 leaf in a VM
            // cannot shadow a valid cluster-shared L2.
            if level < 2 || shared.len() <= sib_count {
                continue;
            }
            let better = match &best {
                None => true,
                Some((best_lvl, best_shared)) => {
                    (level, shared.len()) > (*best_lvl, best_shared.len())
                }
            };
            if better {
                best = Some((level, shared));
            }
        }

        if let Some((_, shared)) = best {
            let id = shared[0];
            for &s in &shared {
                llc_cache.insert(s, id);
            }
        }
    }

    // Pass 2: emit finalized topology so every known sibling shares one core and LLC.
    cpus.iter()
        .map(|&cpu| {
            let core_id = core_cache.get(&cpu).map_or(cpu, |&(id, _)| id);
            let llc_id = llc_cache
                .get(&cpu)
                .or_else(|| llc_cache.get(&core_id))
                .copied()
                .unwrap_or(UNKNOWN_LLC);
            CpuTopo {
                cpu,
                llc: llc_id,
                core: core_id,
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn detect_linux_numa_nodes() -> Option<u32> {
    let raw = std::fs::read_to_string("/sys/devices/system/node/online").ok()?;
    let nodes = crate::cpuset::parse_cpulist(&raw).ok()?;
    Some(nodes.len() as u32)
}

#[cfg(target_os = "linux")]
fn detect_linux_mem_mb() -> Option<u64> {
    let host_mb = (|| {
        let raw = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024);
            }
        }
        None
    })();

    let proc_cgroup = std::fs::read_to_string("/proc/self/cgroup").ok();
    let cgroup_mb =
        detect_cgroup_mem_limit_bytes(Path::new("/sys/fs/cgroup"), proc_cgroup.as_deref())
            .map(|b| (b / (1024 * 1024)).max(1));

    match (host_mb, cgroup_mb) {
        (Some(h), Some(c)) => Some(h.min(c)),
        (Some(h), None) => Some(h),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

/// Find the tightest cgroup v2 (`memory.max`) or v1 (`memory.limit_in_bytes`) limit
/// across this process's cgroup hierarchy, walking from its own cgroup up to `cgroup_root`.
#[cfg(any(target_os = "linux", test))]
fn detect_cgroup_mem_limit_bytes(
    cgroup_root: &Path,
    proc_self_cgroup: Option<&str>,
) -> Option<u64> {
    const SENTINEL: u64 = 1u64 << 60;
    let parse_limit = |p: &Path| -> Option<u64> {
        std::fs::read_to_string(p)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&b| b > 0 && b < SENTINEL)
    };

    let mut min_limit: Option<u64> = None;
    let update_min = |min_limit: &mut Option<u64>, val: Option<u64>| {
        if let Some(v) = val {
            *min_limit = Some(min_limit.map_or(v, |cur| cur.min(v)));
        }
    };

    // Walk cgroup v2 unified hierarchy (`0::<rel_path>`) from leaf up to `cgroup_root`.
    let v2_rel = proc_self_cgroup.and_then(parse_cgroup_v2_path);
    let mut cur = match v2_rel.as_deref() {
        Some(rel) if !rel.is_empty() => cgroup_root.join(rel),
        _ => cgroup_root.to_path_buf(),
    };
    loop {
        update_min(&mut min_limit, parse_limit(&cur.join("memory.max")));
        if cur == cgroup_root {
            break;
        }
        match cur.parent() {
            Some(parent) if parent.starts_with(cgroup_root) => cur = parent.to_path_buf(),
            _ => break,
        }
    }

    if min_limit.is_some() {
        return min_limit;
    }

    // Fallback: cgroup v1 memory controller.
    let v1_root = cgroup_root.join("memory");
    let v1_rel = proc_self_cgroup.and_then(parse_cgroup_v1_memory_path);
    let mut cur = match v1_rel.as_deref() {
        Some(rel) if !rel.is_empty() => v1_root.join(rel),
        _ => v1_root.clone(),
    };
    loop {
        update_min(
            &mut min_limit,
            parse_limit(&cur.join("memory.limit_in_bytes")),
        );
        if cur == v1_root {
            break;
        }
        match cur.parent() {
            Some(parent) if parent.starts_with(&v1_root) => cur = parent.to_path_buf(),
            _ => break,
        }
    }
    min_limit
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_v2_path(proc_self_cgroup: &str) -> Option<String> {
    for line in proc_self_cgroup.lines() {
        if let Some(path) = line.strip_prefix("0::") {
            let trimmed = path.trim().trim_start_matches('/');
            return Some(trimmed.to_string());
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_v1_memory_path(proc_self_cgroup: &str) -> Option<String> {
    for line in proc_self_cgroup.lines() {
        let mut parts = line.splitn(3, ':');
        let _id = parts.next()?;
        let controllers = parts.next()?;
        let path = parts.next()?;
        if controllers.split(',').any(|c| c == "memory") {
            return Some(path.trim().trim_start_matches('/').to_string());
        }
    }
    None
}

pub fn configure_detached_daemon(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Close every descriptor above stderr. Call at startup, before any thread or descriptor exists.
pub fn close_inherited_fds() {
    let fds: Vec<libc::c_int> = std::fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|&fd| fd >= 3)
        .collect();
    for fd in fds {
        unsafe { libc::close(fd) };
    }
}

fn is_safe_pgid(pid: u32) -> bool {
    pid > 1 && pid <= i32::MAX as u32
}

/// Confirm `pid` is a safe, live process group leader (`getpgid(pid) == pid`).
pub fn verify_is_pgrp_leader(pid: u32) -> bool {
    if !is_safe_pgid(pid) {
        return false;
    }
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    pgid == pid as libc::pid_t
}

/// Return the parent PID of `pid`, used to verify that a registered child PGID actually belongs
/// to the client holding a foreground lease.
#[cfg(target_os = "macos")]
pub fn process_ppid(pid: u32) -> Option<u32> {
    if !is_safe_pgid(pid) {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast::<libc::c_void>(),
            size,
        )
    };
    if rc != size {
        return None;
    }
    Some(info.pbi_ppid)
}

#[cfg(target_os = "linux")]
pub fn process_ppid(pid: u32) -> Option<u32> {
    if !is_safe_pgid(pid) {
        return None;
    }
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_ppid(&stat)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_ppid(stat: &[u8]) -> Option<u32> {
    let rparen = stat.iter().rposition(|&b| b == b')')?;
    let after_comm = std::str::from_utf8(&stat[rparen + 1..]).ok()?;
    // Field 3 is `state` (index 0), so field 4 (`ppid`) is index 1.
    after_comm.split_ascii_whitespace().nth(1)?.parse().ok()
}

/// Return a platform-specific start-time identity for `pid`, used to guard against PID reuse.
#[cfg(target_os = "macos")]
pub fn process_start_time(pid: u32) -> Option<u64> {
    if !is_safe_pgid(pid) {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast::<libc::c_void>(),
            size,
        )
    };
    if rc != size {
        return None;
    }
    info.pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)
}

#[cfg(target_os = "linux")]
pub fn process_start_time(pid: u32) -> Option<u64> {
    if !is_safe_pgid(pid) {
        return None;
    }
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_start_time(&stat)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_start_time(stat: &[u8]) -> Option<u64> {
    // Field 2 (`comm`) is enclosed in parentheses and may contain spaces, `)`, or non-UTF-8 bytes.
    let rparen = stat.iter().rposition(|&b| b == b')')?;
    let after_comm = std::str::from_utf8(&stat[rparen + 1..]).ok()?;
    // Fields after `comm` start at field 3 (`state`), so field 22 (`starttime`) is index 19.
    after_comm.split_ascii_whitespace().nth(19)?.parse().ok()
}

pub fn signal_pid(pid: u32, sig: i32) {
    if is_safe_pgid(pid) {
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

pub fn signal_pgrp(pid: u32, sig: i32) {
    if is_safe_pgid(pid) {
        unsafe {
            libc::kill(-(pid as libc::pid_t), sig);
        }
    }
}

fn wait_pgrp_after_sigkill(pid: u32) {
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    while std::time::Instant::now() < deadline {
        if unsafe { libc::kill(-(pid as libc::pid_t), 0) != 0 } {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn kill_pgrp_graceful(pid: u32, grace: Duration) {
    kill_pgrp_graceful_and_wake(pid, None, grace);
}

pub fn kill_pgrp_graceful_and_wake(pid: u32, wake_pid: Option<u32>, grace: Duration) {
    if !is_safe_pgid(pid) {
        return;
    }
    // Send SIGCONT alongside SIGTERM so a job stopped from a terminal (Ctrl-Z) handles SIGTERM,
    // then wake a stopped lease client so it can reap the child and release its slot.
    signal_pgrp(pid, libc::SIGTERM);
    signal_pgrp(pid, libc::SIGCONT);
    if let Some(wpid) = wake_pid {
        signal_pid(wpid, libc::SIGCONT);
    }
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        let alive = unsafe { libc::kill(-(pid as libc::pid_t), 0) == 0 };
        if !alive {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_pgrp(pid, libc::SIGKILL);
    if let Some(wpid) = wake_pid {
        signal_pid(wpid, libc::SIGCONT);
    }
    wait_pgrp_after_sigkill(pid);
}

/// Wait until no process remains in process group `pid`, escalating to `SIGKILL`
/// if surviving grandchildren outlive `timeout`.
pub fn wait_pgrp_gone(pid: u32, timeout: Duration) {
    if !is_safe_pgid(pid) {
        return;
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let alive = unsafe { libc::kill(-(pid as libc::pid_t), 0) == 0 };
        if !alive {
            return;
        }
        if std::time::Instant::now() >= deadline {
            signal_pgrp(pid, libc::SIGKILL);
            wait_pgrp_after_sigkill(pid);
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChildWaitState {
    Running,
    ExitedUnreaped,
    Gone,
}

/// Inspect direct child `pid` without reaping it (`WNOWAIT`), so an exited zombie still pins
/// `pid` in the process table while we signal its process group.
pub fn child_wait_state(pid: u32) -> ChildWaitState {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc < 0 {
        return if io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
            ChildWaitState::Gone
        } else {
            ChildWaitState::Running
        };
    }
    if info.si_signo == libc::SIGCHLD {
        ChildWaitState::ExitedUnreaped
    } else {
        ChildWaitState::Running
    }
}

// Shutdown signal flag (shared by daemon and status --watch).

static SHUTDOWN_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn shutdown_signal_handler(sig: libc::c_int) {
    let _ = SHUTDOWN_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
}

fn make_shutdown_sigaction() -> libc::sigaction {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = shutdown_signal_handler as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        sa
    }
}

pub fn install_shutdown_signal_handlers() {
    SHUTDOWN_SIGNAL.store(0, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let sa = make_shutdown_sigaction();
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

/// Install shutdown handlers for `status -w` (including `SIGHUP`), preserving inherited
/// `SIG_IGN` (e.g. `nohup`) and resetting `SIGCHLD` to `SIG_DFL` so `waitid`/`wait` work.
pub fn install_watch_signal_handlers() {
    SHUTDOWN_SIGNAL.store(0, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        let sa = make_shutdown_sigaction();
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
            {
                continue;
            }
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

pub fn shutdown_signal_received() -> bool {
    SHUTDOWN_SIGNAL.load(Ordering::SeqCst) != 0
}

pub fn shutdown_signal() -> Option<i32> {
    let sig = SHUTDOWN_SIGNAL.load(Ordering::SeqCst);
    (sig != 0).then_some(sig)
}

/// Write `buf` to stdout in chunks of at most 512 bytes (macOS `PIPE_BUF`), polling `POLLOUT`
/// so a full pipe cannot hang shutdown. When `interruptible` is `true`, returns
/// `ErrorKind::Interrupted` on a shutdown signal; otherwise gives up after 100ms total so
/// terminal teardown cannot stall on a paused TTY.
pub fn write_stdout_bounded(mut buf: &[u8], interruptible: bool) -> io::Result<()> {
    const CHUNK: usize = 512;
    let deadline = (!interruptible).then(|| Instant::now() + Duration::from_millis(100));
    while !buf.is_empty() {
        if interruptible && shutdown_signal_received() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let poll_ms = match deadline {
            Some(dl) => match dl.checked_duration_since(Instant::now()) {
                Some(rem) => (rem.as_millis() as libc::c_int).max(1),
                None => return Err(io::Error::from(io::ErrorKind::TimedOut)),
            },
            None => 50,
        };
        let mut pfd = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: libc::POLLOUT,
            revents: 0,
        };
        let prc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
        if prc == 0 {
            if !interruptible {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            continue;
        }
        if prc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        // macOS returns POLLNVAL for `/dev/null`, so fall through to `write(2)`, which succeeds
        // immediately on `/dev/null` and returns `EBADF` on a closed fd.
        let n = buf.len().min(CHUNK);
        let rc =
            unsafe { libc::write(libc::STDOUT_FILENO, buf.as_ptr().cast::<libc::c_void>(), n) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "stdout write returned 0",
            ));
        }
        buf = &buf[rc as usize..];
    }
    Ok(())
}

/// Ignore Ctrl-Z (SIGTSTP), which would return to the shell with watch mode's terminal state
/// (alternate screen, hidden cursor, no-echo input) still active.
pub fn ignore_terminal_suspend() {
    unsafe { libc::signal(libc::SIGTSTP, libc::SIG_IGN) };
}

/// Deliver stdin key presses immediately and without echo until dropped. Ctrl-C still sends SIGINT.
pub struct KeyInput {
    saved: libc::termios,
}

impl KeyInput {
    /// Return `None` if stdin is not a terminal.
    pub fn open() -> Option<Self> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return None;
        }
        let mut mode = saved;
        mode.c_iflag &= !libc::IXON;
        mode.c_lflag &= !(libc::ICANON | libc::ECHO);
        // Make `read` return at once when no key is waiting.
        mode.c_cc[libc::VMIN] = 0;
        mode.c_cc[libc::VTIME] = 0;
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &mode) };
        Some(Self { saved })
    }

    pub fn pressed(&self, key: u8) -> bool {
        let mut buf = [0u8; 64];
        let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
        n > 0 && buf[..n as usize].contains(&key)
    }
}

impl Drop for KeyInput {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved) };
    }
}

// Foreground signal forwarding (installed before spawn, restores oldact on drop).

// Negative values target a process group (-pgid); positive values target a single pid.
static ACTIVE_CHILD_TARGET: AtomicI32 = AtomicI32::new(0);
static FORWARD_SIGINT: AtomicBool = AtomicBool::new(true);
static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward_signal_handler(sig: libc::c_int) {
    LAST_SIGNAL.store(sig, Ordering::SeqCst);
    if sig == libc::SIGINT && !FORWARD_SIGINT.load(Ordering::SeqCst) {
        return;
    }
    let target = ACTIVE_CHILD_TARGET.load(Ordering::SeqCst);
    if target != 0 {
        unsafe {
            libc::kill(target, sig);
            if target < 0 {
                // Wake a child stopped from a terminal (Ctrl-Z) so it handles the forwarded signal.
                libc::kill(target, libc::SIGCONT);
            }
        }
    }
}

pub struct ForegroundSignalGuard {
    old_int: libc::sigaction,
    old_term: libc::sigaction,
    old_hup: libc::sigaction,
}

impl ForegroundSignalGuard {
    /// Install handlers before `Command::spawn` so signals during spawn are never lost.
    pub fn install_before_spawn() -> Self {
        LAST_SIGNAL.store(0, Ordering::SeqCst);
        ACTIVE_CHILD_TARGET.store(0, Ordering::SeqCst);
        FORWARD_SIGINT.store(true, Ordering::SeqCst);
        unsafe {
            let mut old_int: libc::sigaction = std::mem::zeroed();
            let mut old_term: libc::sigaction = std::mem::zeroed();
            let mut old_hup: libc::sigaction = std::mem::zeroed();

            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = forward_signal_handler as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;

            libc::sigaction(libc::SIGINT, &sa, &mut old_int);
            libc::sigaction(libc::SIGTERM, &sa, &mut old_term);
            libc::sigaction(libc::SIGHUP, &sa, &mut old_hup);

            Self {
                old_int,
                old_term,
                old_hup,
            }
        }
    }

    pub fn attach_child(&self, child_pid: u32) {
        if is_safe_pgid(child_pid) {
            FORWARD_SIGINT.store(true, Ordering::SeqCst);
            self.attach_target(-(child_pid as i32));
        }
    }

    /// Attach a child that shares this process's own process group (e.g., nested foreground
    /// runs and SSH foreground invocations). Avoids sending a duplicate `SIGINT` when the
    /// controlling terminal already delivered Ctrl-C to the entire foreground process group.
    pub fn attach_shared_pgrp_pid(&self, child_pid: u32) {
        if is_safe_pgid(child_pid) {
            let own_pgid = unsafe { libc::getpgrp() };
            let tty_fg = open_foreground_tty(own_pgid).is_some();
            FORWARD_SIGINT.store(!tty_fg, Ordering::SeqCst);
            self.attach_target(child_pid as i32);
        }
    }

    fn attach_target(&self, target: i32) {
        ACTIVE_CHILD_TARGET.store(target, Ordering::SeqCst);
        let pending = LAST_SIGNAL.load(Ordering::SeqCst);
        if pending != 0 && (pending != libc::SIGINT || FORWARD_SIGINT.load(Ordering::SeqCst)) {
            unsafe {
                libc::kill(target, pending);
            }
        }
    }

    pub fn received_signal() -> Option<i32> {
        let sig = LAST_SIGNAL.load(Ordering::SeqCst);
        if sig != 0 { Some(sig) } else { None }
    }
}

impl Drop for ForegroundSignalGuard {
    fn drop(&mut self) {
        ACTIVE_CHILD_TARGET.store(0, Ordering::SeqCst);
        FORWARD_SIGINT.store(true, Ordering::SeqCst);
        unsafe {
            libc::sigaction(libc::SIGINT, &self.old_int, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.old_term, std::ptr::null_mut());
            libc::sigaction(libc::SIGHUP, &self.old_hup, std::ptr::null_mut());
        }
    }
}

// Foreground terminal job control.

/// Make `pgid` the terminal's foreground process group. SIGTTOU is blocked because the caller
/// is in a background group whenever it hands the terminal over or takes it back.
unsafe fn set_tty_pgrp(tty_fd: RawFd, pgid: libc::pid_t) {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTTOU);
        libc::sigprocmask(libc::SIG_BLOCK, &set, &mut old);
        libc::tcsetpgrp(tty_fd, pgid);
        libc::sigprocmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
    }
}

fn stdout_is_pipe_or_socket() -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(libc::STDOUT_FILENO, &mut st) } != 0 {
        return false;
    }
    let ftype = st.st_mode & libc::S_IFMT;
    ftype == libc::S_IFIFO || ftype == libc::S_IFSOCK
}

fn open_foreground_tty(own_pgid: libc::pid_t) -> Option<OwnedFd> {
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/tty")
    {
        return (unsafe { libc::tcgetpgrp(file.as_raw_fd()) } == own_pgid).then(|| file.into());
    }
    // Fall back to stdio if /dev/tty is inaccessible (e.g. inside a sandbox).
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        if unsafe { libc::tcgetpgrp(fd) } == own_pgid {
            let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
            if dup >= 0 {
                return Some(unsafe { OwnedFd::from_raw_fd(dup) });
            }
        }
    }
    None
}

/// Gives the terminal to a foreground child's process group and takes it back on drop.
pub struct TtyForegroundGuard {
    tty: OwnedFd,
    own_pgid: libc::pid_t,
    child_has_tty: bool,
}

impl TtyForegroundGuard {
    /// Return a guard if this process is in its controlling terminal's foreground group and
    /// stdout is not a pipe or socket. Call after `configure_child_process`.
    pub fn install(cmd: &mut Command) -> Option<Self> {
        // With stdout piped, a pager later in the pipeline needs the terminal instead.
        if stdout_is_pipe_or_socket() {
            return None;
        }
        let own_pgid = unsafe { libc::getpgrp() };
        let tty = open_foreground_tty(own_pgid)?;
        let tty_fd = tty.as_raw_fd();
        unsafe {
            cmd.pre_exec(move || {
                set_tty_pgrp(tty_fd, libc::getpid());
                Ok(())
            });
        }
        Some(Self {
            tty,
            own_pgid,
            child_has_tty: true,
        })
    }

    /// Wait for the child to exit. When the terminal stops the child (Ctrl-Z), stop this
    /// process too so the shell regains control, and resume the child once continued.
    pub fn wait_child(&mut self, child_pid: u32) -> io::Result<ExitStatus> {
        let pid = child_pid as libc::pid_t;
        let tty_fd = self.tty.as_raw_fd();
        loop {
            let mut status: libc::c_int = 0;
            if unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) } < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            if !libc::WIFSTOPPED(status) {
                return Ok(ExitStatus::from_raw(status));
            }
            unsafe {
                // A backgrounded child stopped by a terminal read never had the terminal.
                if self.child_has_tty {
                    set_tty_pgrp(tty_fd, self.own_pgid);
                }
                // The kernel discards SIGTSTP in an orphaned group (no job-control shell to
                // resume us), in which case the child simply continues.
                libc::kill(0, libc::SIGTSTP);
                // After `bg` the shell keeps the terminal, so the child stays in the background.
                self.child_has_tty = libc::tcgetpgrp(tty_fd) == self.own_pgid;
                if self.child_has_tty {
                    set_tty_pgrp(tty_fd, pid);
                }
            }
            signal_pgrp(child_pid, libc::SIGCONT);
        }
    }
}

impl Drop for TtyForegroundGuard {
    fn drop(&mut self) {
        if self.child_has_tty {
            unsafe { set_tty_pgrp(self.tty.as_raw_fd(), self.own_pgid) };
        }
    }
}

/// Wait for a foreground child that does not have the terminal. If the child is stopped by
/// SIGTTIN/SIGTTOU (trying to use the terminal from its background group), terminate its group
/// instead of hanging.
pub fn wait_child_without_tty(child_pid: u32) -> io::Result<(ExitStatus, bool)> {
    let pid = child_pid as libc::pid_t;
    loop {
        let mut status: libc::c_int = 0;
        if unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) } < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if !libc::WIFSTOPPED(status) {
            return Ok((ExitStatus::from_raw(status), false));
        }
        let sig = libc::WSTOPSIG(status);
        if sig == libc::SIGTTIN || sig == libc::SIGTTOU {
            if stdout_is_pipe_or_socket() {
                eprintln!(
                    "[ration] error: the command tried to use the terminal while stdout is piped"
                );
            } else {
                eprintln!(
                    "[ration] error: the command tried to use the terminal without foreground control"
                );
            }
            signal_pgrp(child_pid, libc::SIGTERM);
            signal_pgrp(child_pid, libc::SIGCONT);
            let deadline = std::time::Instant::now() + Duration::from_millis(3200);
            let mut escalated = false;
            loop {
                let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
                if rc > 0 {
                    return Ok((ExitStatus::from_raw(status), true));
                }
                if rc < 0 {
                    return Err(io::Error::last_os_error());
                }
                if !escalated && std::time::Instant::now() >= deadline {
                    signal_pgrp(child_pid, libc::SIGKILL);
                    escalated = true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_tightest_nested_cgroup_v2_and_v1_memory_limits() {
        let root = std::env::temp_dir().join(format!("rationd-cgroup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        // Nested cgroup v2: parent slice sets 8 GiB, leaf scope sets "max".
        let leaf = root.join("user.slice/user-1000.slice/session-1.scope");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(
            root.join("user.slice/user-1000.slice/memory.max"),
            "8589934592\n",
        )
        .unwrap();
        std::fs::write(leaf.join("memory.max"), "max\n").unwrap();
        assert_eq!(
            detect_cgroup_mem_limit_bytes(
                &root,
                Some("0::/user.slice/user-1000.slice/session-1.scope\n")
            ),
            Some(8_589_934_592)
        );

        // Tighter leaf limit wins over ancestor limit.
        std::fs::write(leaf.join("memory.max"), "2147483648\n").unwrap();
        assert_eq!(
            detect_cgroup_mem_limit_bytes(
                &root,
                Some("0::/user.slice/user-1000.slice/session-1.scope\n")
            ),
            Some(2_147_483_648)
        );

        // cgroup v1 fallback when no v2 limits exist.
        let v1_root = root.join("v1");
        let v1_leaf = v1_root.join("memory/kubepods/pod1");
        std::fs::create_dir_all(&v1_leaf).unwrap();
        std::fs::write(v1_leaf.join("memory.limit_in_bytes"), "4294967296\n").unwrap();
        assert_eq!(
            detect_cgroup_mem_limit_bytes(&v1_root, Some("4:memory:/kubepods/pod1\n")),
            Some(4_294_967_296)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_linux_sysfs_llc_smt_and_vm_guard() {
        use crate::cpuset::{CpuTopo, UNKNOWN_LLC};

        let root = std::env::temp_dir().join(format!("rationd-topo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let write_file = |rel: &str, content: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        };

        // EPYC-like CCD 0 (0-1 + SMT 128-129) and CCD 1 (8-9 + SMT 136-137) with L1/L2/L3.
        for &(cpu, sibs, l3) in &[
            (0, "0,128", "0-1,128-129"),
            (1, "1,129", "0-1,128-129"),
            (128, "0,128", "0-1,128-129"),
            (8, "8,136", "8-9,136-137"),
        ] {
            write_file(&format!("cpu{cpu}/topology/thread_siblings_list"), sibs);
            write_file(&format!("cpu{cpu}/cache/index0/level"), "1");
            write_file(&format!("cpu{cpu}/cache/index0/type"), "Data");
            write_file(&format!("cpu{cpu}/cache/index0/shared_cpu_list"), sibs);
            write_file(&format!("cpu{cpu}/cache/index1/level"), "4");
            write_file(&format!("cpu{cpu}/cache/index1/type"), "Instruction");
            write_file(&format!("cpu{cpu}/cache/index1/shared_cpu_list"), "0-255");
            write_file(&format!("cpu{cpu}/cache/index2/level"), "2");
            write_file(&format!("cpu{cpu}/cache/index2/type"), "Unified");
            write_file(&format!("cpu{cpu}/cache/index2/shared_cpu_list"), sibs);
            write_file(&format!("cpu{cpu}/cache/index3/level"), "3");
            write_file(&format!("cpu{cpu}/cache/index3/type"), "Unified");
            write_file(&format!("cpu{cpu}/cache/index3/shared_cpu_list"), l3);
        }

        // ARM-like cluster-shared L2 plus an unshared synthetic L3 leaf (must not shadow L2),
        // using core_cpus_list fallback.
        write_file("cpu16/topology/core_cpus_list", "16");
        write_file("cpu16/cache/index0/level", "2");
        write_file("cpu16/cache/index0/type", "Unified");
        write_file("cpu16/cache/index0/shared_cpu_list", "16-19");
        write_file("cpu16/cache/index1/level", "3");
        write_file("cpu16/cache/index1/type", "Unified");
        write_file("cpu16/cache/index1/shared_cpu_list", "16");

        // VM with SMT2 + fake per-core L3 (shared_cpu_list == sib_count == 2): UNKNOWN_LLC + core 20.
        for cpu in [20u32, 21] {
            write_file(&format!("cpu{cpu}/topology/thread_siblings_list"), "20,21");
            write_file(&format!("cpu{cpu}/cache/index0/level"), "3");
            write_file(&format!("cpu{cpu}/cache/index0/type"), "Unified");
            write_file(&format!("cpu{cpu}/cache/index0/shared_cpu_list"), "20-21");
        }

        // Partial sysfs: cpu30 lacks topology/cache files, while sibling cpu31 reports both.
        write_file("cpu31/topology/thread_siblings_list", "30,31");
        write_file("cpu31/cache/index0/level", "3");
        write_file("cpu31/cache/index0/type", "Unified");
        write_file("cpu31/cache/index0/shared_cpu_list", "30-33");

        let got = detect_cpu_topology_from(&root, &[0, 1, 8, 16, 20, 21, 30, 31, 99, 128]);
        assert_eq!(
            got,
            vec![
                CpuTopo {
                    cpu: 0,
                    llc: 0,
                    core: 0
                },
                CpuTopo {
                    cpu: 1,
                    llc: 0,
                    core: 1
                },
                CpuTopo {
                    cpu: 8,
                    llc: 8,
                    core: 8
                },
                CpuTopo {
                    cpu: 16,
                    llc: 16,
                    core: 16
                },
                CpuTopo {
                    cpu: 20,
                    llc: UNKNOWN_LLC,
                    core: 20
                },
                CpuTopo {
                    cpu: 21,
                    llc: UNKNOWN_LLC,
                    core: 20
                },
                CpuTopo {
                    cpu: 30,
                    llc: 30,
                    core: 30
                },
                CpuTopo {
                    cpu: 31,
                    llc: 30,
                    core: 30
                },
                CpuTopo {
                    cpu: 99,
                    llc: UNKNOWN_LLC,
                    core: 99
                },
                CpuTopo {
                    cpu: 128,
                    llc: 0,
                    core: 0
                },
            ]
        );

        assert!(detect_cpu_topology_from(&root.join("nonexistent"), &[0, 1]).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_linux_proc_stat_start_time_and_ppid_with_tricky_comm() {
        let normal =
            b"42 (sleep) S 1 42 42 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 987654321 100 10\n";
        assert_eq!(parse_proc_stat_start_time(normal), Some(987654321));
        assert_eq!(parse_proc_stat_ppid(normal), Some(1));

        let tricky =
            b"42 (a (b) \xff c) S 999 42 42 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 123456 100 10\n";
        assert_eq!(parse_proc_stat_start_time(tricky), Some(123456));
        assert_eq!(parse_proc_stat_ppid(tricky), Some(999));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_cpu_set_handles_cpus_above_128() {
        const { assert!(LINUX_CPU_SET_BITS >= 1024) };
        let ids = [0, 127, 128, 255];
        let (set, added) = cpu_set_from_ids(&ids);
        assert_eq!(added, ids.len());
        assert_eq!(cpu_set_to_ids(&set), ids);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resolve_live_exe_recovers_from_deleted_homebrew_cellar_path() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("rationd-live-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let v1_bin = root.join("Cellar/ration/0.1.0/bin");
        let v2_bin = root.join("Cellar/ration/0.2.0/bin");
        std::fs::create_dir_all(&v1_bin).unwrap();
        std::fs::create_dir_all(&v2_bin).unwrap();
        std::fs::create_dir_all(root.join("opt")).unwrap();

        let v1_exe = v1_bin.join("ration");
        let v2_exe = v2_bin.join("ration");
        std::fs::write(&v1_exe, b"v1").unwrap();
        std::fs::write(&v2_exe, b"v2").unwrap();
        std::fs::set_permissions(&v2_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let v1_canon = std::fs::canonicalize(&v1_exe).unwrap();
        let v2_canon = std::fs::canonicalize(&v2_exe).unwrap();
        let prefix_canon = std::fs::canonicalize(&root).unwrap();

        let opt_link = root.join("opt/ration");
        symlink("../Cellar/ration/0.2.0", &opt_link).unwrap();
        std::fs::remove_dir_all(root.join("Cellar/ration/0.1.0")).unwrap();

        let expected_opt_bin = prefix_canon.join("opt/ration/bin/ration");
        let recovered = resolve_live_exe(&v1_canon);
        assert_eq!(recovered, expected_opt_bin);
        assert_eq!(std::fs::canonicalize(&recovered).unwrap(), v2_canon);

        // Live paths also stay on the unversioned `opt` link rather than pinning to Cellar.
        assert_eq!(resolve_live_exe(&expected_opt_bin), expected_opt_bin);
        assert_eq!(resolve_live_exe(&v2_canon), expected_opt_bin);

        let _ = std::fs::remove_dir_all(&root);
    }
}
