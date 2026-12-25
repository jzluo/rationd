use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread;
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
    /// Detect host or container hardware using the given allowed CPU list.
    pub fn detect_with_allowed(allowed: Vec<u32>) -> Self {
        let avail = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1)
            .max(1);
        let total_cpus = if !allowed.is_empty() {
            (allowed.len() as u32).min(avail).max(1)
        } else {
            avail
        };

        #[cfg(target_os = "macos")]
        let (p0_name, p0_cpus, p1_name, p1_cpus, numa_nodes, total_mem_mb) = (
            sysctl_string("hw.perflevel0.name"),
            sysctl_u32("hw.perflevel0.physicalcpu"),
            sysctl_string("hw.perflevel1.name"),
            sysctl_u32("hw.perflevel1.physicalcpu"),
            None,
            sysctl_u64("hw.memsize").map(|b| b / (1024 * 1024)),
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
pub(crate) fn sysctl_u32(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut val = 0u32;
    let mut size = std::mem::size_of::<u32>();
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            (&mut val as *mut u32).cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<u32>()).then_some(val)
}

#[cfg(target_os = "macos")]
pub(crate) fn sysctl_u64(name: &str) -> Option<u64> {
    let cname = CString::new(name).ok()?;
    let mut val = 0u64;
    let mut size = std::mem::size_of::<u64>();
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            (&mut val as *mut u64).cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<u64>()).then_some(val)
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
    (rc == 0 && cred.pid > 0).then_some(cred.pid as u32)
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

/// Place the child in a new session (`setsid`, for managed jobs) or process group (`setpgid`),
/// optionally lower CPU priority to at least `min_nice`, and pin Linux CPU affinity.
pub fn configure_child_process(
    cmd: &mut Command,
    new_session: bool,
    affinity_cpus: &[u32],
    min_nice: Option<i32>,
) {
    // Pre-build the affinity bitmask before `fork()` so `pre_exec` stays strictly async-signal-safe.
    #[cfg(target_os = "linux")]
    let affinity_mask = affinity_mask_from_ids(affinity_cpus);
    #[cfg(not(target_os = "linux"))]
    let _ = affinity_cpus;

    unsafe {
        cmd.pre_exec(move || {
            if new_session {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(nice_val) = min_nice {
                // Only lower priority (never raise it if already nicer than `nice_val`).
                let cur = libc::getpriority(libc::PRIO_PROCESS, 0);
                let target = cur.max(nice_val);
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, target);
            }
            #[cfg(target_os = "linux")]
            if !affinity_mask.is_empty() && apply_linux_affinity_mask(&affinity_mask) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Maximum affinity mask buffer size in bytes (65,536 CPUs, matching `cpuset::MAX_CPU_ID`).
#[cfg(any(target_os = "linux", test))]
const MAX_AFFINITY_MASK_BYTES: usize = 8192;

#[cfg(any(target_os = "linux", test))]
fn affinity_mask_from_ids(cpus: &[u32]) -> Vec<usize> {
    let Some(&max_cpu) = cpus.iter().max() else {
        return Vec::new();
    };
    let word_bytes = std::mem::size_of::<usize>();
    let word_bits = usize::BITS as usize;
    let max_bits = MAX_AFFINITY_MASK_BYTES * 8;
    let capped_max = (max_cpu as usize).min(max_bits.saturating_sub(1));
    let min_words = (128 / word_bytes).max(1);
    let needed_words = (capped_max / word_bits) + 1;
    let mut mask = vec![0usize; needed_words.max(min_words)];
    let mut added = 0usize;
    for &cpu in cpus {
        let idx = cpu as usize;
        if idx < max_bits {
            mask[idx / word_bits] |= 1usize << (idx % word_bits);
            added += 1;
        }
    }
    if added == 0 { Vec::new() } else { mask }
}

#[cfg(any(target_os = "linux", test))]
fn affinity_mask_to_ids(mask: &[usize], valid_bytes: usize) -> Vec<u32> {
    let word_bytes = std::mem::size_of::<usize>();
    let word_bits = usize::BITS as usize;
    let valid_words = (valid_bytes / word_bytes).min(mask.len());
    let mut out = Vec::new();
    for (wi, &word) in mask.iter().take(valid_words).enumerate() {
        let mut w = word;
        while w != 0 {
            let bit = w.trailing_zeros() as usize;
            out.push((wi * word_bits + bit) as u32);
            w &= w - 1;
        }
    }
    out
}

/// Detect the CPU IDs allowed for this process via `SYS_sched_getaffinity`, growing the buffer
/// dynamically for hosts with >1024 CPUs (and avoiding musl's 128-bit `CPU_SETSIZE`).
#[cfg(target_os = "linux")]
pub fn detect_allowed_cpus() -> Vec<u32> {
    let word_bytes = std::mem::size_of::<usize>();
    let mut words = (128 / word_bytes).max(1);
    let max_words = (MAX_AFFINITY_MASK_BYTES / word_bytes).max(words);
    loop {
        let mut buf = vec![0usize; words];
        let byte_len = buf.len() * word_bytes;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_sched_getaffinity,
                0 as libc::pid_t,
                byte_len,
                buf.as_mut_ptr(),
            )
        };
        if rc >= 0 {
            return affinity_mask_to_ids(&buf, rc as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINVAL) && words < max_words {
            words = (words * 2).min(max_words);
            continue;
        }
        return Vec::new();
    }
}

#[cfg(not(target_os = "linux"))]
pub fn detect_allowed_cpus() -> Vec<u32> {
    Vec::new()
}

/// Async-signal-safe `sched_setaffinity(0, ...)` supporting >1024 CPUs (and musl).
/// Returns the raw syscall return code (`0` on success, `-1` on error with `errno` set).
#[cfg(target_os = "linux")]
unsafe fn apply_linux_affinity_mask(mask: &[usize]) -> libc::c_long {
    if mask.is_empty() {
        return 0;
    }
    let byte_len = std::mem::size_of_val(mask);
    unsafe {
        libc::syscall(
            libc::SYS_sched_setaffinity,
            0 as libc::pid_t,
            byte_len,
            mask.as_ptr(),
        )
    }
}

/// Return present Linux CPU IDs from `/sys/devices/system/cpu/present` (falling back to
/// `online`), or an empty list if unavailable.
#[cfg(target_os = "linux")]
pub fn detect_present_cpus() -> Vec<u32> {
    std::fs::read_to_string("/sys/devices/system/cpu/present")
        .or_else(|_| std::fs::read_to_string("/sys/devices/system/cpu/online"))
        .ok()
        .and_then(|raw| crate::cpuset::parse_cpulist(raw.trim()).ok())
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
pub fn detect_present_cpus() -> Vec<u32> {
    Vec::new()
}

#[cfg(any(target_os = "linux", test))]
fn cgroup_v2_dir_has_limit(dir: &Path) -> bool {
    if let Ok(raw) = std::fs::read_to_string(dir.join("cpu.max"))
        && raw
            .split_whitespace()
            .next()
            .is_some_and(|q| q.parse::<u64>().is_ok())
    {
        return true;
    }
    for file in ["memory.max", "memory.high"] {
        if let Ok(raw) = std::fs::read_to_string(dir.join(file))
            && raw.trim().parse::<u64>().is_ok()
        {
            return true;
        }
    }
    std::fs::read_to_string(dir.join("cpuset.cpus")).is_ok_and(|raw| !raw.trim().is_empty())
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CgroupScopeSafety {
    Safe,
    NoCgroupV2,
    OutsideUserSlice,
    EnclosingLimit,
}

/// Check whether migrating into
/// `<cgroup_root>/user.slice/user-<uid>.slice/user@<uid>.service/app.slice` is safe.
/// Requires cgroup v2 inside `user-<uid>.slice`, with none of `cpu.max`, `memory.max`,
/// `memory.high`, or `cpuset.cpus` set on any cgroup from the process's cgroup up to
/// (excluding) the first ancestor shared with `app.slice`.
#[cfg(any(target_os = "linux", test))]
fn classify_cgroup_v2_for_user_scope(
    cgroup_root: &Path,
    uid: u32,
    proc_self_cgroup: Option<&str>,
) -> CgroupScopeSafety {
    if proc_self_cgroup.and_then(parse_cgroup_v2_path).is_none() {
        return CgroupScopeSafety::NoCgroupV2;
    }
    let ancestors = cgroup_v2_ancestors(cgroup_root, proc_self_cgroup);
    let Some(leaf) = ancestors.first() else {
        return CgroupScopeSafety::OutsideUserSlice;
    };
    let user_slice = cgroup_root.join(format!("user.slice/user-{uid}.slice"));
    if !leaf.starts_with(&user_slice) {
        return CgroupScopeSafety::OutsideUserSlice;
    }
    let app_slice = user_slice.join(format!("user@{uid}.service/app.slice"));
    for dir in &ancestors {
        if app_slice.starts_with(dir) {
            break;
        }
        if cgroup_v2_dir_has_limit(dir) {
            return CgroupScopeSafety::EnclosingLimit;
        }
    }
    CgroupScopeSafety::Safe
}

#[cfg(target_os = "linux")]
fn lookup_env_value(
    key: &str,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
) -> Option<String> {
    set_env.get(key).cloned().or_else(|| match env {
        Some(map) => map.get(key).cloned(),
        None => std::env::var(key).ok(),
    })
}

/// Probe `$XDG_RUNTIME_DIR/systemd/private` (the socket `systemd-run --user` connects to).
/// Requires an absolute `XDG_RUNTIME_DIR` and `SO_PEERCRED` matching UID with a visible PID.
#[cfg(target_os = "linux")]
fn systemd_user_bus_reachable(
    uid: u32,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
) -> bool {
    let Some(xdg) = lookup_env_value("XDG_RUNTIME_DIR", env, set_env) else {
        return false;
    };
    let xdg_path = Path::new(&xdg);
    if !xdg_path.is_absolute() {
        return false;
    }
    let Ok(stream) = UnixStream::connect(xdg_path.join("systemd/private")) else {
        return false;
    };
    peer_uid(&stream).ok() == Some(uid) && peer_pid(&stream).is_some()
}

/// Resolved `systemd-run --user --scope` wrapper command and its unique `.scope` unit name.
pub struct SystemdScopeWrap {
    pub unit_name: String,
    pub argv: Vec<String>,
}

/// Result of deciding whether to wrap a command in a transient user systemd scope.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum SystemdQuotaOutcome {
    Wrap(SystemdScopeWrap),
    Skip,
    Unavailable(&'static str),
}

#[cfg(any(target_os = "linux", test))]
fn parse_systemd_major_version(output: &str) -> Option<u32> {
    let first_line = output.lines().next()?;
    let mut words = first_line.split_whitespace();
    if words.next() != Some("systemd") {
        return None;
    }
    let ver = words.next()?;
    let digits: String = ver.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok()
}

#[cfg(target_os = "linux")]
fn systemd_run_major_version(bin: &str) -> Option<u32> {
    static VERSION: OnceLock<Option<u32>> = OnceLock::new();
    *VERSION.get_or_init(|| {
        let out = Command::new(bin)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| parse_systemd_major_version(&String::from_utf8_lossy(&out.stdout)))
            .flatten()
    })
}

#[cfg(target_os = "linux")]
fn find_system_bin(name: &str) -> Option<String> {
    for prefix in ["/usr/bin", "/bin"] {
        let cand = Path::new(prefix).join(name);
        if is_executable(&cand) {
            return cand.to_str().map(str::to_string);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(name);
            if is_executable(&cand) {
                return cand.to_str().map(str::to_string);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
enum QuotaProbeError {
    NoCgroupV2,
    OutsideUserSlice,
    EnclosingLimit,
    CpuNotDelegated,
    BusUnreachable,
    SystemdRunMissing,
    SystemdVersionUnknown,
    LingeringOff,
}

#[cfg(target_os = "linux")]
impl QuotaProbeError {
    fn reason(self) -> &'static str {
        match self {
            Self::NoCgroupV2 => "no cgroup v2",
            Self::OutsideUserSlice => "outside user systemd slice",
            Self::EnclosingLimit => "enclosing cgroup sets limits",
            Self::CpuNotDelegated => "cpu controller not delegated",
            Self::BusUnreachable => "systemd user bus unreachable",
            Self::SystemdRunMissing => "systemd-run not found",
            Self::SystemdVersionUnknown => "systemd version unknown",
            Self::LingeringOff => "lingering is off; run loginctl enable-linger",
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_systemd_cpu_quota_bin(
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
    launching_pid: Option<u32>,
) -> Result<&'static str, QuotaProbeError> {
    let uid = current_euid();
    let cg_path = match launching_pid {
        Some(pid) => format!("/proc/{pid}/cgroup"),
        None => "/proc/self/cgroup".to_string(),
    };
    let proc_cg = std::fs::read_to_string(&cg_path).map_err(|_| QuotaProbeError::NoCgroupV2)?;
    match classify_cgroup_v2_for_user_scope(Path::new("/sys/fs/cgroup"), uid, Some(&proc_cg)) {
        CgroupScopeSafety::Safe => {}
        CgroupScopeSafety::NoCgroupV2 => return Err(QuotaProbeError::NoCgroupV2),
        CgroupScopeSafety::OutsideUserSlice => return Err(QuotaProbeError::OutsideUserSlice),
        CgroupScopeSafety::EnclosingLimit => return Err(QuotaProbeError::EnclosingLimit),
    }

    // Require delegated `cpu` controller on `user@<euid>.service`.
    let user_service_ctrl = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/cgroup.controllers"
    ));
    let ctrls = std::fs::read_to_string(&user_service_ctrl)
        .map_err(|_| QuotaProbeError::CpuNotDelegated)?;
    if !ctrls.split_whitespace().any(|c| c == "cpu") {
        return Err(QuotaProbeError::CpuNotDelegated);
    }

    if !systemd_user_bus_reachable(uid, env, set_env) {
        return Err(QuotaProbeError::BusUnreachable);
    }

    static SYSTEMD_RUN: OnceLock<Option<String>> = OnceLock::new();
    let bin = SYSTEMD_RUN
        .get_or_init(|| find_system_bin("systemd-run"))
        .as_deref()
        .ok_or(QuotaProbeError::SystemdRunMissing)?;

    if !user_lingers(uid) {
        return Err(QuotaProbeError::LingeringOff);
    }
    Ok(bin)
}

/// Check whether systemd keeps the user's service running after their last logout. Without
/// lingering, logging out would stop every job that runs in that service.
#[cfg(target_os = "linux")]
fn user_lingers(uid: u32) -> bool {
    let Some(bin) = find_system_bin("loginctl") else {
        return false;
    };
    // Query by UID because static musl builds can't look up the names of network users.
    Command::new(bin)
        .args([
            "show-user",
            &uid.to_string(),
            "--property=Linger",
            "--value",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|out| out.stdout.trim_ascii() == b"yes")
}

/// Human-readable Linux cgroup v2 CPU limit status for `ration config` and `ration status`.
/// Returns `None` off Linux.
#[cfg(target_os = "linux")]
pub fn cpu_quota_status(enabled: bool, launching_pid: Option<u32>) -> Option<String> {
    if !enabled {
        return Some("off".to_string());
    }
    let empty = BTreeMap::new();
    let desc = match probe_systemd_cpu_quota_bin(None, &empty, launching_pid) {
        Ok(_) => "enforced".to_string(),
        Err(err) => format!("not enforced ({})", err.reason()),
    };
    Some(desc)
}

#[cfg(not(target_os = "linux"))]
pub fn cpu_quota_status(_enabled: bool, _launching_pid: Option<u32>) -> Option<String> {
    None
}

/// Build a `systemd-run --user --scope` prefix enforcing `CPUQuota=<effective_cpus * 100>%`
/// (`cpu.max`) when delegated cgroup v2 CPU limits are available. Low-priority jobs also get
/// `CPUWeight=11` (the cgroup weight equivalent of nice 10).
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub fn systemd_cpu_quota_prefix(
    effective_cpus: u32,
    enabled: bool,
    low_priority: bool,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
    inner_prog: &str,
    resolved_prog: &str,
    inner_args: &[String],
) -> SystemdQuotaOutcome {
    if !enabled || effective_cpus == 0 {
        return SystemdQuotaOutcome::Skip;
    }
    // Avoid double-wrapping when the user is already invoking `systemd-run` directly.
    if Path::new(inner_prog).file_name().and_then(|n| n.to_str()) == Some("systemd-run")
        || Path::new(resolved_prog)
            .file_name()
            .and_then(|n| n.to_str())
            == Some("systemd-run")
    {
        return SystemdQuotaOutcome::Skip;
    }
    let bin = match probe_systemd_cpu_quota_bin(env, set_env, None) {
        Ok(bin) => bin,
        Err(err) => return SystemdQuotaOutcome::Unavailable(err.reason()),
    };

    // Starting in systemd 258, `systemd-run --scope` defaults to `--expand-environment=yes`,
    // rewriting `$NAME` / `${NAME}` inside command arguments before exec. Check `resolved_prog`
    // and `inner_args` for `$`, and only run `--version` when one is present: pass
    // `--expand-environment=no` on systemd >= 254, or run unwrapped if version detection fails.
    let needs_no_expand = resolved_prog.contains('$') || inner_args.iter().any(|a| a.contains('$'));
    let pass_no_expand = if needs_no_expand {
        match systemd_run_major_version(bin) {
            Some(v) if v >= 254 => true,
            Some(_) => false,
            None => {
                return SystemdQuotaOutcome::Unavailable(
                    QuotaProbeError::SystemdVersionUnknown.reason(),
                );
            }
        }
    } else {
        false
    };

    // Use an explicit unique scope name so jobs that exec into their own `systemd-run --scope`
    // in the same PID do not collide with systemd 256+'s default `run-p<PID>-i<pidfd>.scope`.
    static SCOPE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SCOPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ts_low = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u32;
    let unit_stem = format!("ration-{pid}-{seq}-{ts_low:x}");
    let unit_name = format!("{unit_stem}.scope");
    let quota_pct = effective_cpus.saturating_mul(100);
    let mut argv = vec![
        bin.to_string(),
        "--user".to_string(),
        "--scope".to_string(),
        "--collect".to_string(),
        "-q".to_string(),
        format!("--unit={unit_stem}"),
    ];
    if pass_no_expand {
        argv.push("--expand-environment=no".to_string());
    }
    argv.push("-p".to_string());
    argv.push(format!("CPUQuota={quota_pct}%"));
    if low_priority {
        argv.push("-p".to_string());
        argv.push("CPUWeight=11".to_string());
    }
    argv.push("--".to_string());
    SystemdQuotaOutcome::Wrap(SystemdScopeWrap { unit_name, argv })
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
pub fn systemd_cpu_quota_prefix(
    _effective_cpus: u32,
    _enabled: bool,
    _low_priority: bool,
    _env: Option<&BTreeMap<String, String>>,
    _set_env: &BTreeMap<String, String>,
    _inner_prog: &str,
    _resolved_prog: &str,
    _inner_args: &[String],
) -> SystemdQuotaOutcome {
    SystemdQuotaOutcome::Skip
}

/// Clean up a transient `ration-*.scope` after the job's root process exits: if surviving
/// processes keep the cgroup populated, clear `CPUQuota` when the budget is returned; if the
/// cgroup is empty and `stop_if_empty` is set (signaled or cancelled jobs), stop the unit so
/// systemd does not leave an empty scope behind.
#[cfg(target_os = "linux")]
pub fn finish_systemd_scope_best_effort(
    unit_name: &str,
    stop_if_empty: bool,
    env: Option<&BTreeMap<String, String>>,
    set_env: &BTreeMap<String, String>,
) {
    let uid = current_euid();
    let events_path = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{unit_name}/cgroup.events"
    ));
    let Ok(events) = std::fs::read_to_string(&events_path) else {
        return;
    };
    let args: &[&str] = if events.lines().any(|l| l.trim() == "populated 1") {
        &[
            "--user",
            "set-property",
            "--runtime",
            unit_name,
            "CPUQuota=",
        ]
    } else if stop_if_empty && events.lines().any(|l| l.trim() == "populated 0") {
        &["--user", "stop", "--no-block", "-q", unit_name]
    } else {
        return;
    };

    static SYSTEMCTL: OnceLock<Option<String>> = OnceLock::new();
    let Some(bin) = SYSTEMCTL
        .get_or_init(|| find_system_bin("systemctl"))
        .as_ref()
    else {
        return;
    };
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
        match lookup_env_value(key, env, set_env) {
            Some(v) => {
                cmd.env(key, v);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn finish_systemd_scope_best_effort(
    _unit_name: &str,
    _stop_if_empty: bool,
    _env: Option<&BTreeMap<String, String>>,
    _set_env: &BTreeMap<String, String>,
) {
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
    let cgroup_mb = detect_cgroup_mem_limit(Path::new("/sys/fs/cgroup"), proc_cgroup.as_deref())
        .map(|(b, _)| (b / (1024 * 1024)).max(1));

    match (host_mb, cgroup_mb) {
        (Some(h), Some(c)) => Some(h.min(c)),
        (Some(h), None) => Some(h),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

/// Return ancestor directories from `root/<rel>` up to `root` (inclusive), never escaping `root`.
/// A container that mounts only its own cgroup at `root` finds its limits there, even when `rel`
/// is a host path that does not exist inside the container.
#[cfg(any(target_os = "linux", test))]
fn cgroup_ancestor_dirs(root: &Path, rel: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let trimmed = rel.map(|r| r.trim_start_matches('/'));
    let mut cur = match trimmed {
        Some(r) if !r.is_empty() && !r.split('/').any(|c| c == "..") => root.join(r),
        _ => root.to_path_buf(),
    };
    loop {
        dirs.push(cur.clone());
        if cur == root {
            break;
        }
        match cur.parent() {
            Some(parent) if parent.starts_with(root) => cur = parent.to_path_buf(),
            _ => break,
        }
    }
    dirs
}

/// Return cgroup v2 directories from the leaf in `proc_self_cgroup` up to `cgroup_root`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn cgroup_v2_ancestors(
    cgroup_root: &Path,
    proc_self_cgroup: Option<&str>,
) -> Vec<PathBuf> {
    let rel = proc_self_cgroup.and_then(parse_cgroup_v2_path);
    cgroup_ancestor_dirs(cgroup_root, rel.as_deref())
}

/// Find the tightest cgroup v2 (`memory.max`) or v1 (`memory.limit_in_bytes`) limit across this
/// process's cgroup hierarchy, along with the outermost directory that sets it.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn detect_cgroup_mem_limit(
    cgroup_root: &Path,
    proc_self_cgroup: Option<&str>,
) -> Option<(u64, PathBuf)> {
    const SENTINEL: u64 = 1u64 << 60;
    let tightest = |dirs: Vec<PathBuf>, file: &str| {
        dirs.into_iter()
            .rev()
            .filter_map(|dir| {
                let raw = std::fs::read_to_string(dir.join(file)).ok()?;
                let limit = raw.trim().parse::<u64>().ok()?;
                (limit > 0 && limit < SENTINEL).then_some((limit, dir))
            })
            .min_by_key(|(limit, _)| *limit)
    };
    tightest(
        cgroup_v2_ancestors(cgroup_root, proc_self_cgroup),
        "memory.max",
    )
    .or_else(|| {
        let rel = proc_self_cgroup.and_then(parse_cgroup_v1_memory_path);
        tightest(
            cgroup_ancestor_dirs(&cgroup_root.join("memory"), rel.as_deref()),
            "memory.limit_in_bytes",
        )
    })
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
        let (Some(_id), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if controllers.split(',').any(|c| c == "memory") {
            return Some(path.trim().trim_start_matches('/').to_string());
        }
    }
    None
}

pub fn configure_detached_daemon(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(move || {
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

fn is_valid_pid(pid: u32) -> bool {
    pid >= 1 && pid <= i32::MAX as u32
}

fn is_safe_pgid(pid: u32) -> bool {
    pid > 1 && pid <= i32::MAX as u32
}

/// Wait until direct child `pid` exits without reaping it (`WNOWAIT`), leaving the zombie in place
/// so the kernel keeps `pid` (and its PGID/SID) pinned against recycling while teardown runs.
pub fn wait_child_exit_nowait(pid: u32) -> io::Result<()> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

/// Create an `O_CLOEXEC` pipe, optionally setting `O_NONBLOCK` on either end.
pub fn create_pipe(nonblock_rd: bool, nonblock_wr: bool) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for (fd, nonblock) in [
        (read_fd.as_raw_fd(), nonblock_rd),
        (write_fd.as_raw_fd(), nonblock_wr),
    ] {
        unsafe {
            let fdflags = libc::fcntl(fd, libc::F_GETFD);
            if fdflags < 0 || libc::fcntl(fd, libc::F_SETFD, fdflags | libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
            if nonblock {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
    }
    Ok((read_fd, write_fd))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    /// Session ID when known (0 for macOS zombies, where XNU clears `PROC_FLAG_SLEADER` and
    /// `getsid` returns `ESRCH`).
    pub sid: u32,
    pub start_time: u64,
    pub is_zombie: bool,
}

/// Inspect `pid`'s parent, process group, session ID, start time, and zombie state.
#[cfg(target_os = "macos")]
pub fn read_proc_info(pid: u32) -> Option<ProcInfo> {
    if !is_valid_pid(pid) {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // Pass `arg = 1` so unreaped zombies remain visible with intact start time and `SZOMB` status.
    // For non-root callers the kernel already refuses other users' PIDs here.
    let rc = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            1,
            (&mut info as *mut libc::proc_bsdinfo).cast::<libc::c_void>(),
            size,
        )
    };
    if rc != size {
        return None;
    }
    let start_time = info
        .pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)?;
    const PROC_FLAG_SLEADER: u32 = 0x20;
    let is_zombie = info.pbi_status == libc::SZOMB;
    let sid = if (info.pbi_flags & PROC_FLAG_SLEADER) != 0 {
        pid
    } else if !is_zombie {
        let s = unsafe { libc::getsid(pid as libc::pid_t) };
        if s > 0 { s as u32 } else { 0 }
    } else {
        0
    };
    Some(ProcInfo {
        pid,
        ppid: info.pbi_ppid,
        pgid: info.pbi_pgid,
        sid,
        start_time,
        is_zombie,
    })
}

#[cfg(target_os = "linux")]
fn proc_matches_self_pid_ns() -> bool {
    static MATCHES: OnceLock<bool> = OnceLock::new();
    if let Some(&cached) = MATCHES.get() {
        return cached;
    }
    let Ok(link) = std::fs::read_link("/proc/self") else {
        return false;
    };
    let matched = link.to_str().and_then(|s| s.parse::<u32>().ok()) == Some(std::process::id());
    *MATCHES.get_or_init(|| matched)
}

#[cfg(target_os = "linux")]
pub fn read_proc_info(pid: u32) -> Option<ProcInfo> {
    if !is_valid_pid(pid) || !proc_matches_self_pid_ns() {
        return None;
    }
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_info(pid, &stat)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_info(pid: u32, stat: &[u8]) -> Option<ProcInfo> {
    // Field 2 (`comm`) is enclosed in parentheses and may contain spaces, `)`, or non-UTF-8 bytes.
    let rparen = stat.iter().rposition(|&b| b == b')')?;
    let after_comm = std::str::from_utf8(&stat[rparen + 1..]).ok()?;
    // Fields after `comm` start at field 3 (`state` = idx 0):
    // 1=ppid, 2=pgrp, 3=session, 17=num_threads, 19=starttime.
    let mut fields = after_comm.split_ascii_whitespace();
    let state = fields.next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    let pgrp_i: i32 = fields.next()?.parse().ok()?;
    let sid_i: i32 = fields.next()?.parse().ok()?;
    let num_threads: u32 = fields.nth(13)?.parse().ok()?;
    let start_time: u64 = fields.nth(1)?.parse().ok()?;
    // A multi-threaded process whose leader exited shows `'Z'` while worker threads still run.
    let is_zombie = (state == "Z" && num_threads <= 1) || state == "X" || state == "x";
    Some(ProcInfo {
        pid,
        ppid,
        pgid: u32::try_from(pgrp_i).unwrap_or(0),
        sid: u32::try_from(sid_i).unwrap_or(0),
        start_time,
        is_zombie,
    })
}

/// Return a platform-specific start-time identity for `pid`, used to guard against PID reuse.
pub fn process_start_time(pid: u32) -> Option<u64> {
    read_proc_info(pid).map(|p| p.start_time)
}

#[cfg(target_os = "linux")]
fn snapshot_processes() -> Option<Vec<ProcInfo>> {
    if !proc_matches_self_pid_ns() {
        return None;
    }
    let my_pid = std::process::id();
    let my_euid = current_euid();
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut out = Vec::new();
    let mut saw_self = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if !is_valid_pid(pid) {
            continue;
        }
        // Skip other non-root users; keep root-owned dirs because `PR_SET_DUMPABLE=0` makes
        // same-UID `/proc/<pid>` root-owned while `/proc/<pid>/stat` remains readable.
        if my_euid != 0
            && let Ok(meta) = std::fs::symlink_metadata(entry.path())
            && meta.uid() != my_euid
            && meta.uid() != 0
        {
            continue;
        }
        if let Ok(stat) = std::fs::read(entry.path().join("stat"))
            && let Some(info) = parse_proc_stat_info(pid, &stat)
        {
            if pid == my_pid {
                saw_self = true;
            }
            out.push(info);
        }
    }
    saw_self.then_some(out)
}

#[cfg(target_os = "macos")]
fn snapshot_processes() -> Option<Vec<ProcInfo>> {
    const PROC_ALL_PIDS: u32 = 1;
    const PROC_UID_ONLY: u32 = 4;
    let euid = current_euid();
    let (kind, arg) = if euid == 0 {
        (PROC_ALL_PIDS, 0)
    } else {
        (PROC_UID_ONLY, euid)
    };
    let est_bytes = unsafe { libc::proc_listpids(kind, arg, std::ptr::null_mut(), 0) };
    if est_bytes <= 0 {
        return None;
    }
    let my_pid = std::process::id();
    let mut cap = (est_bytes as usize / std::mem::size_of::<libc::c_int>())
        .saturating_add(64)
        .max(256);
    for _ in 0..3 {
        let mut pids: Vec<libc::c_int> = vec![0; cap];
        let buf_bytes = (pids.len() * std::mem::size_of::<libc::c_int>()) as libc::c_int;
        let got_bytes =
            unsafe { libc::proc_listpids(kind, arg, pids.as_mut_ptr().cast(), buf_bytes) };
        if got_bytes < 0 {
            return None;
        }
        let count = (got_bytes as usize / std::mem::size_of::<libc::c_int>()).min(pids.len());
        if count < pids.len() {
            let mut out = Vec::with_capacity(count);
            let mut saw_self = false;
            for &raw_pid in &pids[..count] {
                if raw_pid < 1 {
                    continue;
                }
                let pid = raw_pid as u32;
                if let Some(info) = read_proc_info(pid) {
                    if pid == my_pid {
                        saw_self = true;
                    }
                    out.push(info);
                }
            }
            return saw_self.then_some(out);
        }
        cap = cap.saturating_mul(2);
    }
    None
}

pub fn signal_pid(pid: u32, sig: i32) {
    if is_safe_pgid(pid) {
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

pub fn signal_verified_pid(pid: u32, expected_start: u64, sig: i32) {
    if read_proc_info(pid).is_some_and(|p| p.start_time == expected_start) {
        signal_pid(pid, sig);
    }
}

pub fn signal_pgrp(pid: u32, sig: i32) {
    let my_pgid = unsafe { libc::getpgrp() } as u32;
    if is_safe_pgid(pid) && pid != my_pgid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), sig);
        }
    }
}

/// Return true if at least one member of process group `pid` exists and can be signalled.
pub fn can_signal_pgrp(pid: u32) -> bool {
    let my_pgid = unsafe { libc::getpgrp() } as u32;
    is_safe_pgid(pid) && pid != my_pgid && unsafe { libc::kill(-(pid as libc::pid_t), 0) } == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobTarget {
    pub root_pid: u32,
    pub root_start_time: Option<u64>,
    /// Expected session ID of the root (for foreground leases: lets disconnect teardown match
    /// surviving same-PGID grandchildren after the root exited without crossing sessions).
    pub root_sid: Option<u32>,
    /// True while this process holds `root_pid` unreaped, pinning its PID/PGID/SID against reuse.
    pub pinned: bool,
}

#[derive(Debug, Clone)]
pub struct JobTree {
    target: JobTarget,
    /// Verified `(pid -> start_time)` members discovered across scans.
    tracked: BTreeMap<u32, u64>,
    /// Live (non-zombie) members from the latest scan.
    live: Vec<ProcInfo>,
    /// True when the root is live or held unreaped (`pinned`), allowing atomic `kill(-root_pid)`.
    root_live_or_pinned: bool,
}

impl JobTree {
    fn from_scan(target: JobTarget, procs: &[ProcInfo], my_pid: u32) -> Self {
        let mut tree = Self {
            target,
            tracked: BTreeMap::new(),
            live: Vec::new(),
            root_live_or_pinned: false,
        };
        tree.scan_with_procs(procs, my_pid);
        tree
    }

    fn scan_with_procs(&mut self, procs: &[ProcInfo], my_pid: u32) {
        let by_pid: BTreeMap<u32, ProcInfo> = procs.iter().map(|&p| (p.pid, p)).collect();
        let raw_root = by_pid.get(&self.target.root_pid).copied();
        let root_mismatched = raw_root.is_some_and(|r| {
            self.target
                .root_start_time
                .is_some_and(|exp| r.start_time != exp)
        });
        let root_info = raw_root.filter(|_| !root_mismatched);
        if let Some(r) = root_info {
            if self.target.root_start_time.is_none() {
                self.target.root_start_time = Some(r.start_time);
            }
            if r.sid == self.target.root_pid {
                self.target.root_sid = Some(self.target.root_pid);
            }
        }
        self.root_live_or_pinned =
            !root_mismatched && (self.target.pinned || root_info.is_some_and(|r| !r.is_zombie));

        self.tracked
            .retain(|&pid, &mut start| by_pid.get(&pid).is_some_and(|p| p.start_time == start));

        let mut matched: BTreeMap<u32, ProcInfo> = BTreeMap::new();
        let add = |matched: &mut BTreeMap<u32, ProcInfo>, info: ProcInfo| -> bool {
            info.pid != my_pid && is_safe_pgid(info.pid) && matched.insert(info.pid, info).is_none()
        };

        if let Some(r) = root_info {
            add(&mut matched, r);
        }
        for &pid in self.tracked.keys() {
            if let Some(&info) = by_pid.get(&pid) {
                add(&mut matched, info);
            }
        }

        // Match root PGID (and root session if the root is a session leader, including macOS
        // zombies whose `sid` reads as 0 once `PROC_FLAG_SLEADER` clears). For an external lease
        // whose root already exited, match surviving members of `pgid == root_pid` only within the
        // registered session and started no earlier than the root.
        if !root_mismatched {
            let root_verified = root_info.is_some() || self.target.pinned;
            let root_is_sleader = root_info.is_some_and(|r| r.sid == self.target.root_pid)
                || (root_verified && self.target.root_sid == Some(self.target.root_pid));
            for &info in procs {
                if root_verified
                    && (info.pgid == self.target.root_pid
                        || (root_is_sleader && info.sid == self.target.root_pid))
                {
                    add(&mut matched, info);
                } else if !root_verified
                    && info.pgid == self.target.root_pid
                    && info.pid != self.target.root_pid
                    && let (Some(exp_sid), Some(min_start)) =
                        (self.target.root_sid, self.target.root_start_time)
                    && info.sid == exp_sid
                    && info.start_time >= min_start
                {
                    add(&mut matched, info);
                }
            }
        }

        // Expand descendants by parent PID and by verified PGID leaders until fixed point.
        loop {
            let mut changed = false;
            for &info in procs {
                if matched.contains_key(&info.pid) {
                    continue;
                }
                let parent_matched = matched.contains_key(&info.ppid);
                let pgid_leader_matched = is_safe_pgid(info.pgid)
                    && matched
                        .get(&info.pgid)
                        .is_some_and(|leader| leader.pgid == leader.pid);
                if (parent_matched || pgid_leader_matched) && add(&mut matched, info) {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        for (&pid, &info) in &matched {
            self.tracked.insert(pid, info.start_time);
        }
        self.live = matched
            .into_values()
            .filter(|p| !p.is_zombie && p.pid != my_pid)
            .collect();
    }

    pub fn capture(target: JobTarget) -> Option<Self> {
        if !is_safe_pgid(target.root_pid) {
            return None;
        }
        let procs = snapshot_processes()?;
        let tree = Self::from_scan(target, &procs, std::process::id());
        if tree.live.is_empty() {
            let root_seen = procs.iter().any(|p| p.pid == target.root_pid);
            // If the scan came back empty while the root is still alive (transient read error or
            // a sandbox hiding other processes, e.g. macOS `(deny process-info* (target others))`),
            // return `None` so `terminate_job` falls back to signalling `-root_pid`.
            let root_hidden_but_live =
                !root_seen && fallback_root_allowed(target) && can_signal_pgrp(target.root_pid);
            let root_live_by_direct_read = read_proc_info(target.root_pid).is_some_and(|p| {
                !p.is_zombie && target.root_start_time.is_none_or(|exp| p.start_time == exp)
            });
            if root_hidden_but_live || root_live_by_direct_read {
                return None;
            }
        }
        Some(tree)
    }

    pub fn refresh(&mut self) -> bool {
        match snapshot_processes() {
            Some(procs) => {
                self.scan_with_procs(&procs, std::process::id());
                true
            }
            None => false,
        }
    }

    /// Downgrade a pinned root after it has been reaped so subsequent refreshes track only
    /// already-verified `(pid, start_time)` descendants (and same-session PGID survivors).
    pub fn unpin_root(&mut self) {
        self.target.pinned = false;
    }

    /// Send `sig` (and optionally `SIGCONT`) once to every live tracked process.
    /// When the root is live or pinned, signal `-root_pid` atomically so children forked during the
    /// process scan also receive `sig`, and signal individually only members in other process groups.
    pub fn signal(&self, sig: i32, send_sigcont: bool) {
        let signalled_root_pgrp =
            self.root_live_or_pinned && self.live.iter().any(|p| p.pgid == self.target.root_pid);
        if signalled_root_pgrp {
            signal_pgrp(self.target.root_pid, sig);
            if send_sigcont && sig != libc::SIGCONT {
                signal_pgrp(self.target.root_pid, libc::SIGCONT);
            }
        }
        for p in &self.live {
            if signalled_root_pgrp && p.pgid == self.target.root_pid {
                continue;
            }
            signal_verified_pid(p.pid, p.start_time, sig);
            if send_sigcont && sig != libc::SIGCONT {
                signal_verified_pid(p.pid, p.start_time, libc::SIGCONT);
            }
        }
    }
}

fn fallback_root_allowed(target: JobTarget) -> bool {
    if target.pinned || target.root_start_time.is_none() {
        return true;
    }
    read_proc_info(target.root_pid).is_some_and(|p| {
        !p.is_zombie
            && p.pgid == target.root_pid
            && target.root_start_time.is_none_or(|exp| p.start_time == exp)
    })
}

fn fallback_pgrp_alive(target: JobTarget) -> bool {
    if !can_signal_pgrp(target.root_pid) {
        return false;
    }
    if let Some(info) = read_proc_info(target.root_pid)
        && target
            .root_start_time
            .is_some_and(|exp| info.start_time != exp)
    {
        return false;
    }
    true
}

/// Terminate `target` (or wait for an already-signalled `tree` when `send_sigterm` is false):
/// optionally send `SIGTERM` + `SIGCONT` once, poll up to `grace` (clamping promptly if
/// `shutdown_flag` flips), then escalate to `SIGKILL` in a bounded loop. When `wake_pid` is set,
/// send `SIGCONT` after initial signalling and again once teardown completes so a `Ctrl-Z`-stopped
/// foreground client always wakes to reap its child and release its lease.
pub fn terminate_job(
    tree: Option<JobTree>,
    target: JobTarget,
    send_sigterm: bool,
    grace: Duration,
    shutdown_flag: Option<&AtomicBool>,
    wake_pid: Option<(u32, u64)>,
) {
    terminate_job_inner(tree, target, send_sigterm, grace, shutdown_flag, wake_pid);
    if let Some((wpid, wstart)) = wake_pid {
        signal_verified_pid(wpid, wstart, libc::SIGCONT);
    }
}

fn terminate_job_inner(
    mut tree: Option<JobTree>,
    target: JobTarget,
    send_sigterm: bool,
    grace: Duration,
    shutdown_flag: Option<&AtomicBool>,
    wake_pid: Option<(u32, u64)>,
) {
    if !is_safe_pgid(target.root_pid) {
        return;
    }
    if tree.is_none() {
        tree = JobTree::capture(target);
    }

    if send_sigterm && !grace.is_zero() {
        if let Some(ref t) = tree {
            if t.live.is_empty() {
                return;
            }
            t.signal(libc::SIGTERM, true);
            if let Some((wpid, wstart)) = wake_pid {
                signal_verified_pid(wpid, wstart, libc::SIGCONT);
            }
            thread::sleep(grace.min(Duration::from_millis(20)));
        } else if fallback_root_allowed(target) {
            signal_pgrp(target.root_pid, libc::SIGTERM);
            signal_pgrp(target.root_pid, libc::SIGCONT);
            if let Some((wpid, wstart)) = wake_pid {
                signal_verified_pid(wpid, wstart, libc::SIGCONT);
            }
            thread::sleep(grace.min(Duration::from_millis(20)));
        } else {
            return;
        }
    } else if tree.is_none() && !fallback_root_allowed(target) {
        return;
    }

    let mut deadline = Instant::now() + grace.saturating_sub(Duration::from_millis(20));
    let mut shutdown_clamped = false;
    while Instant::now() < deadline {
        if let Some(flag) = shutdown_flag
            && !shutdown_clamped
            && flag.load(Ordering::SeqCst)
        {
            shutdown_clamped = true;
            deadline = deadline.min(Instant::now() + Duration::from_millis(1500));
        }
        if let Some(ref mut t) = tree {
            if t.refresh() && t.live.is_empty() {
                return;
            }
        } else if !fallback_pgrp_alive(target) {
            return;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        thread::sleep(rem.min(Duration::from_millis(100)));
    }

    let kill_budget = if shutdown_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
        Duration::from_millis(500)
    } else {
        // Large-memory processes can take multiple seconds in kernel exit_mm().
        Duration::from_secs(5)
    };
    let kill_deadline = Instant::now() + kill_budget;
    loop {
        if let Some(ref mut t) = tree {
            if t.refresh() && t.live.is_empty() {
                return;
            }
            t.signal(libc::SIGKILL, false);
            if target.pinned {
                signal_pgrp(target.root_pid, libc::SIGKILL);
            }
        } else if fallback_pgrp_alive(target) {
            signal_pgrp(target.root_pid, libc::SIGKILL);
        } else {
            return;
        }
        if Instant::now() >= kill_deadline {
            if let Some(ref t) = tree
                && !t.live.is_empty()
            {
                eprintln!(
                    "[ration] warning: {} process(es) in job tree (root {}) survived SIGKILL",
                    t.live.len(),
                    target.root_pid
                );
            }
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub fn kill_job_graceful(
    target: JobTarget,
    grace: Duration,
    shutdown_flag: Option<&AtomicBool>,
    wake_pid: Option<(u32, u64)>,
) {
    terminate_job(None, target, true, grace, shutdown_flag, wake_pid);
}

/// Wait until no process remains in process group `pid`, escalating to `SIGKILL` if surviving
/// grandchildren outlive `timeout`.
pub fn wait_pgrp_gone(pid: u32, timeout: Duration) {
    if !is_safe_pgid(pid) {
        return;
    }
    let deadline = Instant::now() + timeout;
    while can_signal_pgrp(pid) {
        if Instant::now() >= deadline {
            signal_pgrp(pid, libc::SIGKILL);
            let kill_deadline = Instant::now() + Duration::from_secs(2);
            while can_signal_pgrp(pid) && Instant::now() < kill_deadline {
                thread::sleep(Duration::from_millis(25));
            }
            return;
        }
        thread::sleep(Duration::from_millis(25));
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

/// Write `buf` to `fd` in chunks of at most 512 bytes (macOS `PIPE_BUF`), polling `POLLOUT`
/// so a full pipe cannot hang indefinitely. When `interruptible` is `true`, returns
/// `ErrorKind::Interrupted` on a shutdown signal. When `cancel_fd` is `Some`, also watches it for
/// `POLLIN | POLLHUP | POLLERR | POLLNVAL` and aborts with `ErrorKind::Interrupted` if it fires.
fn write_fd_bounded(
    fd: libc::c_int,
    mut buf: &[u8],
    timeout: Option<Duration>,
    interruptible: bool,
    cancel_fd: Option<libc::c_int>,
) -> io::Result<()> {
    const CHUNK: usize = 512;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let is_socket =
        unsafe { libc::fstat(fd, &mut st) } == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFSOCK;
    #[cfg(not(target_os = "linux"))]
    let socket_chunk = if is_socket {
        // macOS XNU ignores `MSG_DONTWAIT` on `AF_UNIX` stream sockets, so cap each `POLLOUT`-gated
        // write to `SO_SNDLOWAT` (falling back to 1 byte), which `poll(POLLOUT)` guarantees is
        // available.
        let mut lowat: libc::c_int = 1;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDLOWAT,
                (&mut lowat as *mut libc::c_int).cast::<libc::c_void>(),
                &mut len,
            )
        };
        if rc == 0 && lowat > 0 {
            CHUNK.min(lowat as usize)
        } else {
            1
        }
    } else {
        CHUNK
    };
    let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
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
        let mut pfds = [
            libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: cancel_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if cancel_fd.is_some() { 2 } else { 1 };
        let prc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, poll_ms) };
        if prc == 0 {
            if deadline.is_some() {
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
        if nfds == 2
            && (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
        {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        if (pfds[0].revents & (libc::POLLOUT | libc::POLLNVAL)) == 0 {
            continue;
        }
        // macOS returns POLLNVAL for `/dev/null`, so fall through to `write(2)`, which succeeds
        // immediately on `/dev/null` and returns `EBADF` on a closed fd. On Linux sockets, use
        // `send(..., MSG_DONTWAIT | MSG_NOSIGNAL)` so a stream socket with `SO_SNDLOWAT=1` and
        // fewer than `n` bytes free (or a concurrent writer) cannot block, without changing
        // `O_NONBLOCK`.
        // On macOS sockets, `socket_chunk` is capped to `SO_SNDLOWAT`.
        #[cfg(target_os = "linux")]
        let (n, rc) = {
            let n = buf.len().min(CHUNK);
            let rc = if is_socket {
                unsafe {
                    libc::send(
                        fd,
                        buf.as_ptr().cast::<libc::c_void>(),
                        n,
                        libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                    )
                }
            } else {
                unsafe { libc::write(fd, buf.as_ptr().cast::<libc::c_void>(), n) }
            };
            (n, rc)
        };
        #[cfg(not(target_os = "linux"))]
        let (_n, rc) = {
            let n = buf.len().min(if is_socket { socket_chunk } else { CHUNK });
            let rc = unsafe { libc::write(fd, buf.as_ptr().cast::<libc::c_void>(), n) };
            (n, rc)
        };
        #[cfg(target_os = "linux")]
        let _ = n;
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            return Err(err);
        }
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "fd write returned 0",
            ));
        }
        buf = &buf[rc as usize..];
    }
    Ok(())
}

/// Write `buf` to stdout in chunks of at most 512 bytes (macOS `PIPE_BUF`), polling `POLLOUT`
/// so a full pipe cannot hang shutdown. When `interruptible` is `true`, returns
/// `ErrorKind::Interrupted` on a shutdown signal; otherwise gives up after 100ms total so
/// terminal teardown cannot stall on a paused TTY.
pub fn write_stdout_bounded(buf: &[u8], interruptible: bool) -> io::Result<()> {
    write_fd_bounded(
        libc::STDOUT_FILENO,
        buf,
        (!interruptible).then_some(Duration::from_millis(100)),
        interruptible,
        None,
    )
}

/// Best-effort bounded write to stderr (50ms timeout) so advisory warnings or cancellation
/// diagnostics while holding a foreground lease can never hang on a full, undrained stderr pipe.
/// Returns immediately if `cancel_fd` becomes readable or closed while waiting for pipe space.
pub fn write_stderr_best_effort(msg: &str, cancel_fd: Option<libc::c_int>) {
    let _ = write_fd_bounded(
        libc::STDERR_FILENO,
        msg.as_bytes(),
        Some(Duration::from_millis(50)),
        false,
        cancel_fd,
    );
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

// Foreground signal forwarding: owned jobs queue signals on a self-pipe for `ration-sig-fwd`;
// shared-pgrp children (nested foreground and SSH) and pipe/thread fallback signal directly.

static FORWARD_SIGINT: AtomicBool = AtomicBool::new(true);
static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);
static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);
static DIRECT_SIGNAL_TARGET: AtomicI32 = AtomicI32::new(0);
static UNFORWARDED_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(target_os = "macos")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__error() }
}

#[cfg(target_os = "linux")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__errno_location() }
}

extern "C" fn forward_signal_handler(sig: libc::c_int) {
    let saved_errno = unsafe { *errno_ptr() };
    LAST_SIGNAL.store(sig, Ordering::SeqCst);
    if sig == libc::SIGINT && !FORWARD_SIGINT.load(Ordering::SeqCst) {
        unsafe { *errno_ptr() = saved_errno };
        return;
    }
    let wr = SIGNAL_PIPE_WR.load(Ordering::SeqCst);
    if wr >= 0 {
        let byte = sig as u8;
        unsafe { libc::write(wr, (&byte as *const u8).cast(), 1) };
    } else {
        let target = DIRECT_SIGNAL_TARGET.load(Ordering::SeqCst);
        if !(-1..=1).contains(&target) {
            unsafe { libc::kill(target, sig) };
        } else {
            UNFORWARDED_SIGNAL.store(sig, Ordering::SeqCst);
        }
    }
    unsafe { *errno_ptr() = saved_errno };
}

pub struct ForegroundSignalGuard {
    old_int: libc::sigaction,
    old_term: libc::sigaction,
    old_hup: libc::sigaction,
    pipe_rd: Option<OwnedFd>,
    pipe_wr: Option<OwnedFd>,
    stop_fwd: Option<Arc<AtomicBool>>,
    forwarder: Option<thread::JoinHandle<Option<JobTree>>>,
}

impl ForegroundSignalGuard {
    /// Install handlers before `Command::spawn` for a foreground job owning its own process group.
    pub fn install_before_spawn() -> Self {
        Self::install_handlers(create_pipe(false, true).ok())
    }

    /// Install handlers before `Command::spawn` for a child sharing this process's process group
    /// (nested foreground runs and SSH).
    pub fn install_for_shared_pgrp() -> Self {
        Self::install_handlers(None)
    }

    fn install_handlers(pipe: Option<(OwnedFd, OwnedFd)>) -> Self {
        LAST_SIGNAL.store(0, Ordering::SeqCst);
        DIRECT_SIGNAL_TARGET.store(0, Ordering::SeqCst);
        UNFORWARDED_SIGNAL.store(0, Ordering::SeqCst);
        FORWARD_SIGINT.store(true, Ordering::SeqCst);
        let (pipe_rd, pipe_wr) = match pipe {
            Some((rd, wr)) => {
                SIGNAL_PIPE_WR.store(wr.as_raw_fd(), Ordering::SeqCst);
                (Some(rd), Some(wr))
            }
            None => {
                SIGNAL_PIPE_WR.store(-1, Ordering::SeqCst);
                (None, None)
            }
        };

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
                pipe_rd,
                pipe_wr,
                stop_fwd: None,
                forwarder: None,
            }
        }
    }

    /// Start forwarding queued/future local signals to `child_pid`'s process tree.
    pub fn attach_child(
        &mut self,
        child_pid: u32,
        child_start_time: Option<u64>,
        child_sid: Option<u32>,
    ) {
        if let Some(rd) = self.pipe_rd.take() {
            let target = JobTarget {
                root_pid: child_pid,
                root_start_time: child_start_time,
                root_sid: child_sid,
                pinned: true,
            };
            let stop_flag = Arc::new(AtomicBool::new(false));
            let stop_fwd = Arc::clone(&stop_flag);
            if let Ok(handle) = thread::Builder::new()
                .name("ration-sig-fwd".to_string())
                .spawn(move || {
                    let mut tree: Option<JobTree> = None;
                    let mut buf = [0u8; 64];
                    loop {
                        if stop_fwd.load(Ordering::SeqCst) {
                            break;
                        }
                        let n = unsafe {
                            libc::read(rd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                        };
                        if n < 0 {
                            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                                continue;
                            }
                            break;
                        }
                        if n == 0 {
                            break;
                        }
                        let slice = &buf[..n as usize];
                        let stop_seen = slice.contains(&0);
                        if let Some(&byte) = slice.iter().rev().find(|&&b| b != 0) {
                            let sig = byte as i32;
                            match tree.as_mut() {
                                Some(t) => {
                                    let _ = t.refresh();
                                    t.signal(sig, true);
                                }
                                None => {
                                    if let Some(t) = JobTree::capture(target) {
                                        t.signal(sig, true);
                                        tree = Some(t);
                                    } else {
                                        signal_pgrp(child_pid, sig);
                                        signal_pgrp(child_pid, libc::SIGCONT);
                                    }
                                }
                            }
                        }
                        if stop_seen || stop_fwd.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    tree
                })
            {
                self.stop_fwd = Some(stop_flag);
                self.forwarder = Some(handle);
                return;
            }
        }
        // Fallback when pipe creation or thread spawn failed: forward directly to `-child_pid`.
        SIGNAL_PIPE_WR.store(-1, Ordering::SeqCst);
        if is_safe_pgid(child_pid) {
            DIRECT_SIGNAL_TARGET.store(-(child_pid as i32), Ordering::SeqCst);
            let pending = UNFORWARDED_SIGNAL.swap(0, Ordering::SeqCst);
            let sig = if pending != 0 {
                pending
            } else {
                LAST_SIGNAL.load(Ordering::SeqCst)
            };
            if sig != 0 {
                signal_pgrp(child_pid, sig);
                signal_pgrp(child_pid, libc::SIGCONT);
            }
        }
    }

    /// Stop forwarding and return any captured `JobTree` while keeping signal handlers installed
    /// so a second signal during teardown cannot kill `ration`.
    pub fn take_forwarded_tree(&mut self) -> Option<JobTree> {
        SIGNAL_PIPE_WR.store(-1, Ordering::SeqCst);
        DIRECT_SIGNAL_TARGET.store(0, Ordering::SeqCst);
        if let Some(stop) = self.stop_fwd.take() {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(ref wr) = self.pipe_wr
            && self.forwarder.is_some()
        {
            // Wake `read()` if the pipe is empty; on `EAGAIN` the pipe is already non-empty so
            // the forwarder cannot block and will observe `stop_fwd` right after reading.
            let stop: u8 = 0;
            unsafe { libc::write(wr.as_raw_fd(), (&stop as *const u8).cast(), 1) };
        }
        self.forwarder.take().and_then(|h| h.join().ok().flatten())
    }

    /// Attach a child that shares this process's own process group (nested foreground and SSH).
    pub fn attach_shared_pgrp_pid(&self, child_pid: u32) {
        if !is_safe_pgid(child_pid) {
            return;
        }
        let own_pgid = unsafe { libc::getpgrp() };
        let tty_fg = open_foreground_tty(own_pgid).is_some();
        FORWARD_SIGINT.store(!tty_fg, Ordering::SeqCst);
        DIRECT_SIGNAL_TARGET.store(child_pid as i32, Ordering::SeqCst);
        let pending = UNFORWARDED_SIGNAL.swap(0, Ordering::SeqCst);
        if pending != 0 && (pending != libc::SIGINT || !tty_fg) {
            signal_pid(child_pid, pending);
        }
    }

    /// Detach a reaped shared-pgrp child before any post-wait cleanup runs.
    pub fn clear_shared_pgrp_pid(&self) {
        DIRECT_SIGNAL_TARGET.store(0, Ordering::SeqCst);
    }

    pub fn received_signal() -> Option<i32> {
        let sig = LAST_SIGNAL.load(Ordering::SeqCst);
        if sig != 0 { Some(sig) } else { None }
    }
}

impl Drop for ForegroundSignalGuard {
    fn drop(&mut self) {
        // Restore handlers first so no late signal runs against partially cleared statics.
        unsafe {
            libc::sigaction(libc::SIGINT, &self.old_int, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.old_term, std::ptr::null_mut());
            libc::sigaction(libc::SIGHUP, &self.old_hup, std::ptr::null_mut());
        }
        let _ = self.take_forwarded_tree();
        FORWARD_SIGINT.store(true, Ordering::SeqCst);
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
                // The kernel discards SIGTSTP in an orphaned group (no job-control shell
                // to resume us), in which case the child simply continues.
                libc::kill(0, libc::SIGTSTP);
                // After `bg` the shell keeps the terminal, so the child stays in background.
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

/// Wait for a child that was not given foreground terminal control. If it stops on SIGTTIN or
/// SIGTTOU, report why and terminate its process tree so ration doesn't hang forever.
pub fn wait_child_without_tty(child_pid: u32) -> io::Result<(ExitStatus, bool)> {
    let pid = child_pid as libc::pid_t;
    let mut killed = false;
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
            return Ok((ExitStatus::from_raw(status), killed));
        }
        let sig = libc::WSTOPSIG(status);
        if (sig == libc::SIGTTIN || sig == libc::SIGTTOU) && !killed {
            if stdout_is_pipe_or_socket() {
                eprintln!(
                    "[ration] error: the command tried to use the terminal while stdout is piped"
                );
            } else {
                eprintln!(
                    "[ration] error: the command tried to use the terminal without foreground control"
                );
            }
            let info = read_proc_info(child_pid);
            kill_job_graceful(
                JobTarget {
                    root_pid: child_pid,
                    root_start_time: info.map(|p| p.start_time),
                    root_sid: info.and_then(|p| (p.sid > 0).then_some(p.sid)),
                    pinned: true,
                },
                Duration::from_millis(3200),
                None,
                None,
            );
            killed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_tightest_nested_cgroup_v2_and_v1_memory_limits() {
        let mem_limit = |root: &Path, cgroup| detect_cgroup_mem_limit(root, cgroup).map(|(b, _)| b);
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
            mem_limit(
                &root,
                Some("0::/user.slice/user-1000.slice/session-1.scope\n")
            ),
            Some(8_589_934_592)
        );

        // Tighter leaf limit wins over ancestor limit.
        std::fs::write(leaf.join("memory.max"), "2147483648\n").unwrap();
        assert_eq!(
            mem_limit(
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
            mem_limit(&v1_root, Some("4:memory:/kubepods/pod1\n")),
            Some(4_294_967_296)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_linux_proc_stat_info_with_tricky_comm_and_multithreaded_zombie() {
        let normal =
            b"42 (sleep) S 1 42 42 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 987654321 100 10\n";
        assert_eq!(
            parse_proc_stat_info(42, normal),
            Some(ProcInfo {
                pid: 42,
                ppid: 1,
                pgid: 42,
                sid: 42,
                start_time: 987654321,
                is_zombie: false,
            })
        );

        let tricky =
            b"42 (a (b) \xff c) Z 999 55 10 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 123456 100 10\n";
        assert_eq!(
            parse_proc_stat_info(42, tricky),
            Some(ProcInfo {
                pid: 42,
                ppid: 999,
                pgid: 55,
                sid: 10,
                start_time: 123456,
                is_zombie: true,
            })
        );

        // Multi-threaded process whose leader exited (`Z`, `num_threads=3`) is still alive.
        let mt_zombie =
            b"42 (worker) Z 999 42 42 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 3 0 123456 100 10\n";
        assert_eq!(
            parse_proc_stat_info(42, mt_zombie).map(|p| p.is_zombie),
            Some(false)
        );
    }

    #[test]
    fn job_tree_tracks_escaped_pgrp_setsid_and_guards_pid_reuse() {
        let p = |pid, ppid, pgid, sid, start_time, is_zombie| ProcInfo {
            pid,
            ppid,
            pgid,
            sid,
            start_time,
            is_zombie,
        };

        // Managed job (root 100, sid 100) spawns `timeout` (101, new pgid 101, sid 100) ->
        // `regenie` (102, pgid 101, sid 100), plus a `setsid` child (103, pgid 103, sid 103),
        // plus an unrelated bystander (200).
        let scan1 = vec![
            p(100, 50, 100, 100, 1000, false),
            p(101, 100, 101, 100, 1010, false),
            p(102, 101, 101, 100, 1020, false),
            p(103, 100, 103, 103, 1030, false),
            p(200, 50, 200, 200, 1040, false),
        ];
        let target = JobTarget {
            root_pid: 100,
            root_start_time: Some(1000),
            root_sid: Some(100),
            pinned: true,
        };
        let mut tree = JobTree::from_scan(target, &scan1, 50);
        let live_pids: Vec<u32> = tree.live.iter().map(|x| x.pid).collect();
        assert_eq!(live_pids, vec![100, 101, 102, 103]);

        // Root 100 becomes an unreaped zombie (WNOWAIT), reparenting 101 and 103 to PID 1.
        // Mock `sid = 0` on the zombie to match macOS XNU clearing `PROC_FLAG_SLEADER` on SZOMB:
        // pre-orphaned session member 104 (`ppid=1, sid=100`) must still match via `root_sid`.
        let scan2 = vec![
            p(100, 50, 100, 0, 1000, true),
            p(101, 1, 101, 100, 1010, false),
            p(102, 101, 101, 100, 1020, false),
            p(103, 1, 103, 103, 1030, false),
            p(104, 1, 104, 100, 1050, false),
            p(200, 50, 200, 200, 1040, false),
        ];
        tree.scan_with_procs(&scan2, 50);
        assert_eq!(
            tree.live.iter().map(|x| x.pid).collect::<Vec<_>>(),
            vec![101, 102, 103, 104]
        );

        // Foreground job: timeout (301) -> grandchild (302) captured pre-signal; after 300 and 301
        // exit, 302 and any child 303 it forks stay tracked without adopting a recycled leaderless PGID.
        let fg_target = JobTarget {
            root_pid: 300,
            root_start_time: Some(2000),
            root_sid: Some(50),
            pinned: true,
        };
        let fg_scan1 = vec![
            p(300, 50, 300, 50, 2000, false),
            p(301, 300, 301, 50, 2010, false),
            p(302, 301, 301, 50, 2020, false),
            p(309, 50, 50, 50, 1900, false),
        ];
        let mut fg_tree = JobTree::from_scan(fg_target, &fg_scan1, 50);
        assert_eq!(
            fg_tree.live.iter().map(|x| x.pid).collect::<Vec<_>>(),
            vec![300, 301, 302]
        );
        let fg_scan2 = vec![
            p(300, 50, 300, 50, 2000, true),
            p(302, 1, 301, 50, 2020, false),
            p(303, 302, 301, 50, 2030, false),
            p(309, 50, 50, 50, 1900, false),
        ];
        fg_tree.scan_with_procs(&fg_scan2, 50);
        assert_eq!(
            fg_tree.live.iter().map(|x| x.pid).collect::<Vec<_>>(),
            vec![302, 303]
        );
        // Once 302/303 exit, an unrelated process group reusing numeric PGID 301 is never matched.
        let recycled_sub_pgid_scan = vec![
            p(300, 50, 300, 50, 2000, true),
            p(304, 1, 301, 50, 9999, false),
            p(309, 50, 50, 50, 1900, false),
        ];
        fg_tree.scan_with_procs(&recycled_sub_pgid_scan, 50);
        assert!(fg_tree.live.is_empty());

        // Recycled root PID with a different start_time is never matched, even when pinned.
        let recycled_scan = vec![p(100, 1, 100, 100, 9999, false)];
        let reused_tree = JobTree::from_scan(target, &recycled_scan, 50);
        assert!(reused_tree.live.is_empty());

        // Unpinned lease disconnect after root exited: matches surviving same-session PGID member
        // started >= root_start_time, but rejects different-session or earlier-started bystanders.
        let lease_disconnect = JobTarget {
            root_pid: 300,
            root_start_time: Some(2000),
            root_sid: Some(50),
            pinned: false,
        };
        let disc_tree = JobTree::from_scan(
            lease_disconnect,
            &[
                p(350, 1, 300, 50, 2050, false),
                p(351, 1, 300, 99, 2050, false),
                p(352, 1, 300, 50, 1999, false),
            ],
            50,
        );
        assert_eq!(
            disc_tree.live.iter().map(|x| x.pid).collect::<Vec<_>>(),
            vec![350]
        );

        // Stale unpinned target without root_sid matches nothing when root is absent.
        let stale_lease = JobTarget {
            root_pid: 300,
            root_start_time: Some(2000),
            root_sid: None,
            pinned: false,
        };
        let stale_tree = JobTree::from_scan(stale_lease, &[p(350, 1, 300, 50, 9999, false)], 50);
        assert!(stale_tree.live.is_empty());

        // Pinned target allows direct-pgrp fallback without /proc; unpinned does not.
        assert!(fallback_root_allowed(target));
        assert!(!fallback_root_allowed(stale_lease));

        // PID 1 is valid for inspection (e.g. daemon as Linux container PID 1) but never matched.
        assert!(is_valid_pid(1));
        assert!(!is_safe_pgid(1));
        let pid1_scan = vec![
            p(1, 0, 1, 1, 1, false),
            p(100, 1, 100, 100, 1000, false),
            p(101, 100, 101, 100, 1010, false),
        ];
        let pid1_tree = JobTree::from_scan(target, &pid1_scan, 1);
        assert_eq!(
            pid1_tree.live.iter().map(|x| x.pid).collect::<Vec<_>>(),
            vec![100, 101]
        );
    }

    #[test]
    fn dynamic_affinity_mask_handles_cpus_above_1024() {
        let ids = [0u32, 1, 127, 128, 255, 1023, 1024, 2047, 4096];
        let mask = affinity_mask_from_ids(&ids);
        let byte_len = std::mem::size_of_val(mask.as_slice());
        assert!(byte_len >= 512);
        assert_eq!(affinity_mask_to_ids(&mask, byte_len), ids);
        assert!(affinity_mask_from_ids(&[]).is_empty());
    }

    #[test]
    fn cgroup_path_sanitization_leaf_limit_check_and_bounded_socket_write() {
        let root = std::env::temp_dir().join(format!(
            "rationd-sys-misc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);

        // 1. Cgroup paths are walked from leaf to root.
        let dirs = cgroup_ancestor_dirs(Path::new("/sys/fs/cgroup"), Some("/user.slice/app"));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/sys/fs/cgroup/user.slice/app"),
                PathBuf::from("/sys/fs/cgroup/user.slice"),
                PathBuf::from("/sys/fs/cgroup"),
            ]
        );

        // 2. Cgroup v2 safety check for user-scope migration.
        let cg_root = root.join("cg");
        let uid = 1000u32;
        let user_slice = cg_root.join("user.slice/user-1000.slice");
        let session = user_slice.join("session-1.scope");
        let custom_slice = user_slice.join("user@1000.service/custom.slice");
        let custom_leaf = custom_slice.join("run-1.scope");
        let slurm_leaf = cg_root.join("slurm/uid_1000/job_1");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&custom_leaf).unwrap();
        std::fs::create_dir_all(&slurm_leaf).unwrap();
        // Limits on shared ancestors (`user-1000.slice`) and unconstrained `max` do not block.
        std::fs::write(user_slice.join("memory.max"), "8589934592\n").unwrap();
        std::fs::write(session.join("memory.max"), "max\n").unwrap();
        std::fs::write(session.join("cpu.max"), "max 100000\n").unwrap();
        assert_eq!(
            classify_cgroup_v2_for_user_scope(
                &cg_root,
                uid,
                Some("0::/user.slice/user-1000.slice/session-1.scope\n"),
            ),
            CgroupScopeSafety::Safe
        );
        // Non-user slice (Slurm/Docker/system.slice) is never migrated.
        assert_eq!(
            classify_cgroup_v2_for_user_scope(&cg_root, uid, Some("0::/slurm/uid_1000/job_1\n"),),
            CgroupScopeSafety::OutsideUserSlice
        );
        // Enclosing custom slice limit (`memory.max` on parent slice) blocks migration.
        std::fs::write(custom_slice.join("memory.max"), "268435456\n").unwrap();
        std::fs::write(custom_leaf.join("memory.max"), "max\n").unwrap();
        assert_eq!(
            classify_cgroup_v2_for_user_scope(
                &cg_root,
                uid,
                Some("0::/user.slice/user-1000.slice/user@1000.service/custom.slice/run-1.scope\n"),
            ),
            CgroupScopeSafety::EnclosingLimit
        );
        // Pure cgroup v1 (no `0::` line) is reported distinctly as `NoCgroupV2`.
        assert_eq!(
            classify_cgroup_v2_for_user_scope(&cg_root, uid, Some("2:cpu:/user.slice\n")),
            CgroupScopeSafety::NoCgroupV2
        );
        // `cpu.max`, `memory.max`, `memory.high`, and `cpuset.cpus` each block migration.
        for (file, val) in [
            ("cpu.max", "400000 100000\n"),
            ("memory.max", "4294967296\n"),
            ("memory.high", "2147483648\n"),
            ("cpuset.cpus", "0-3\n"),
        ] {
            let dir = root.join(format!("lim-{file}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(file), val).unwrap();
            assert!(
                cgroup_v2_dir_has_limit(&dir),
                "expected {file}={val:?} to count as explicit limit"
            );
        }

        assert_eq!(
            parse_systemd_major_version("systemd 258 (258.1-1)\n+PAM"),
            Some(258)
        );
        assert_eq!(
            parse_systemd_major_version("systemd 253.4 (253)"),
            Some(253)
        );
        assert_eq!(parse_systemd_major_version("not systemd"), None);

        // 3. `write_fd_bounded` never blocks indefinitely on a blocking Unix stream socket with
        //    `SO_SNDLOWAT=1` and only 1 byte free.
        use std::io::{Read, Write};
        let (mut sock_w, mut sock_r) = std::os::unix::net::UnixStream::pair().unwrap();
        sock_w.set_nonblocking(true).unwrap();
        let chunk = [b'x'; 4096];
        while sock_w.write(&chunk).is_ok() {}
        while sock_w.write(b"x").is_ok() {}
        let mut one = [0u8; 1];
        sock_r.read_exact(&mut one).unwrap();
        sock_w.set_nonblocking(false).unwrap();
        let wfd = sock_w.as_raw_fd();
        #[cfg(target_os = "macos")]
        {
            let lowat: libc::c_int = 1;
            let rc = unsafe {
                libc::setsockopt(
                    wfd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDLOWAT,
                    (&lowat as *const libc::c_int).cast::<libc::c_void>(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0);
        }
        let t0 = Instant::now();
        let _ = write_fd_bounded(
            wfd,
            b"[ration] warning: host is busy\n",
            Some(Duration::from_millis(50)),
            false,
            None,
        );
        assert!(
            t0.elapsed() < Duration::from_millis(300),
            "write_fd_bounded stalled on stream socket with 1 byte free: {:?}",
            t0.elapsed()
        );

        let _ = std::fs::remove_dir_all(&root);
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
