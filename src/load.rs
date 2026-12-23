use crate::protocol::{HostLoad, LoadScope};
use std::time::Duration;

#[cfg(any(target_os = "linux", test))]
use crate::sys;
#[cfg(any(target_os = "linux", test))]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

const SAMPLE_WINDOW: Duration = Duration::from_millis(100);
const MIB: u64 = 1024 * 1024;

fn round2(v: f64) -> f32 {
    if !v.is_finite() || v <= 0.0 {
        0.0
    } else {
        ((v * 100.0).round() / 100.0) as f32
    }
}

/// Return a warning when external CPU usage is high enough to contend with an `--exclusive` job.
pub fn external_busy_warning(load: &HostLoad) -> Option<String> {
    let base = match load.scope {
        LoadScope::Container => "container",
        LoadScope::Host => "host",
    };
    let (busy, total, scope) = match (load.pool_cpu_busy, load.pool_cpu_total) {
        (Some(pb), Some(pt)) if pt > 0 => (
            pb,
            pt,
            if pt == load.cpu_total {
                base
            } else {
                "cpu_pool"
            },
        ),
        _ => (load.cpu_busy, load.cpu_total, base),
    };
    if total == 0 || !busy.is_finite() {
        return None;
    }
    let total_f = total as f32;
    let threshold = (total_f * 0.25).min(4.0).max(total_f * 0.10);
    (busy >= threshold).then(|| {
        format!(
            "{scope} is busy ({busy:.1}/{total} CPUs active; --exclusive only serializes ration jobs)"
        )
    })
}

/// Read live host or container CPU and memory usage over a 100 ms window.
#[cfg(target_os = "linux")]
pub fn sample_host_load(pool_cpus: &[u32]) -> Option<HostLoad> {
    let mut pool: Vec<u32> = pool_cpus.to_vec();
    pool.sort_unstable();
    pool.dedup();

    let proc_cgroup = std::fs::read_to_string("/proc/self/cgroup").ok();
    let cg_root = Path::new("/sys/fs/cgroup");
    let cg_cpu = detect_cgroup_v2_cpu_quota(cg_root, proc_cgroup.as_deref());

    let (cpu_busy, cpu_total, scope, per_cpu) = if let Some((quota_total, stat_path)) = cg_cpu {
        let prev_us = read_key_u64_file(&stat_path, "usage_usec")?;
        let prev_stat = (!pool.is_empty()).then(read_proc_stat).flatten();
        let t0 = std::time::Instant::now();
        std::thread::sleep(SAMPLE_WINDOW);
        let cur_us = read_key_u64_file(&stat_path, "usage_usec")?;
        let wall_us = t0.elapsed().as_micros();
        if wall_us == 0 {
            return None;
        }
        let cur_stat = (!pool.is_empty()).then(read_proc_stat).flatten();
        let busy = round2(
            (cur_us.saturating_sub(prev_us) as f64 / wall_us as f64).clamp(0.0, quota_total as f64),
        );
        let per_cpu = match (prev_stat, cur_stat) {
            (Some(p), Some(c)) => diff_proc_stat_per_cpu(&p, &c),
            _ => BTreeMap::new(),
        };
        (busy, quota_total, LoadScope::Container, per_cpu)
    } else {
        let prev = read_proc_stat()?;
        std::thread::sleep(SAMPLE_WINDOW);
        let cur = read_proc_stat()?;
        let allowed = sys::detect_allowed_cpus();
        diff_proc_stat(&prev, &cur, &allowed)?
    };

    let (pool_cpu_busy, pool_cpu_total) = (!pool.is_empty() && !per_cpu.is_empty())
        .then(|| (sum_cpu_busy(&per_cpu, &pool), pool.len() as u32))
        .unzip();
    let (mem_used_mb, mem_total_mb) =
        sample_linux_mem_mb_from(Path::new("/proc/meminfo"), cg_root, proc_cgroup.as_deref())
            .unzip();

    Some(HostLoad {
        cpu_busy,
        cpu_total,
        pool_cpu_busy,
        pool_cpu_total,
        mem_used_mb,
        mem_total_mb,
        scope,
    })
}

#[cfg(target_os = "linux")]
fn read_proc_stat() -> Option<BTreeMap<u32, (u64, u64)>> {
    let parsed = parse_proc_stat(&std::fs::read_to_string("/proc/stat").ok()?);
    (!parsed.is_empty()).then_some(parsed)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(raw: &str) -> BTreeMap<u32, (u64, u64)> {
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(cpu_id) = fields
            .next()
            .and_then(|s| s.strip_prefix("cpu"))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let vals: Vec<u64> = fields
            .take(8)
            .map_while(|s| s.parse::<u64>().ok())
            .collect();
        if vals.len() < 4 {
            continue;
        }
        // Linux already folds guest and guest_nice into user and nice.
        let busy = [0, 1, 2, 5, 6, 7].into_iter().fold(0u64, |acc, i| {
            acc.saturating_add(vals.get(i).copied().unwrap_or(0))
        });
        out.insert(
            cpu_id,
            (
                busy,
                vals[3].saturating_add(vals.get(4).copied().unwrap_or(0)),
            ),
        );
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn diff_proc_stat_per_cpu(
    prev: &BTreeMap<u32, (u64, u64)>,
    cur: &BTreeMap<u32, (u64, u64)>,
) -> BTreeMap<u32, f64> {
    let mut per_cpu = BTreeMap::new();
    for (&cpu, &(cb, ci)) in cur {
        if let Some(&(pb, pi)) = prev.get(&cpu) {
            let busy_d = cb.saturating_sub(pb);
            let total_d = busy_d.saturating_add(ci.saturating_sub(pi));
            if total_d > 0 {
                per_cpu.insert(cpu, (busy_d as f64 / total_d as f64).clamp(0.0, 1.0));
            }
        }
    }
    per_cpu
}

#[cfg(any(target_os = "linux", test))]
fn sum_cpu_busy(per_cpu: &BTreeMap<u32, f64>, cpus: &[u32]) -> f32 {
    let sum: f64 = cpus
        .iter()
        .map(|cpu| per_cpu.get(cpu).copied().unwrap_or(0.0))
        .sum();
    round2(sum.clamp(0.0, cpus.len() as f64))
}

#[cfg(any(target_os = "linux", test))]
fn diff_proc_stat(
    prev: &BTreeMap<u32, (u64, u64)>,
    cur: &BTreeMap<u32, (u64, u64)>,
    allowed_cpus: &[u32],
) -> Option<(f32, u32, LoadScope, BTreeMap<u32, f64>)> {
    if cur.is_empty() {
        return None;
    }
    let per_cpu = diff_proc_stat_per_cpu(prev, cur);
    let allowed: Vec<u32> = allowed_cpus
        .iter()
        .copied()
        .filter(|cpu| cur.contains_key(cpu))
        .collect::<BTreeSet<u32>>()
        .into_iter()
        .collect();
    let (scope, targets) = if !allowed.is_empty() && allowed.len() < cur.len() {
        (LoadScope::Container, allowed)
    } else {
        (LoadScope::Host, cur.keys().copied().collect())
    };
    if !targets.iter().any(|cpu| per_cpu.contains_key(cpu)) {
        return None;
    }
    let cpu_total = targets.len() as u32;
    Some((sum_cpu_busy(&per_cpu, &targets), cpu_total, scope, per_cpu))
}

#[cfg(any(target_os = "linux", test))]
fn read_key_u64_file(path: &Path, key: &str) -> Option<u64> {
    let raw = std::fs::read_to_string(path).ok()?;
    raw.lines().find_map(|line| {
        let rest = line.strip_prefix(key)?;
        rest.starts_with(char::is_whitespace)
            .then(|| rest.split_whitespace().next()?.parse().ok())
            .flatten()
    })
}

/// Find the tightest cgroup v2 `cpu.max` across this process's cgroup hierarchy and return
/// `(quota_cpus_rounded_up, cpu_stat_path)` when that cgroup's `cpu.stat` is readable.
#[cfg(any(target_os = "linux", test))]
fn detect_cgroup_v2_cpu_quota(
    cgroup_root: &Path,
    proc_self_cgroup: Option<&str>,
) -> Option<(u32, PathBuf)> {
    let mut min_quota: Option<(f64, PathBuf)> = None;
    for dir in sys::cgroup_v2_ancestors(cgroup_root, proc_self_cgroup) {
        let Ok(raw) = std::fs::read_to_string(dir.join("cpu.max")) else {
            continue;
        };
        let mut parts = raw.split_whitespace();
        let q = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let p = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if q > 0 && p > 0 {
            let cpus = q as f64 / p as f64;
            if min_quota.as_ref().is_none_or(|(cur, _)| cpus <= *cur) {
                min_quota = Some((cpus, dir));
            }
        }
    }
    let (quota_cpus, limit_dir) = min_quota?;
    let stat_path = limit_dir.join("cpu.stat");
    read_key_u64_file(&stat_path, "usage_usec")?;
    Some((quota_cpus.ceil().max(1.0) as u32, stat_path))
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_meminfo(raw: &str) -> Option<(u64, u64)> {
    let (mut total_kb, mut avail_kb, mut free_kb, mut buffers_kb, mut cached_kb) =
        (None, None, None, 0u64, 0u64);
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let Some((key, val)) = parts
            .next()
            .zip(parts.next().and_then(|s| s.parse::<u64>().ok()))
        else {
            continue;
        };
        match key {
            "MemTotal:" => total_kb = Some(val),
            "MemAvailable:" => avail_kb = Some(val),
            "MemFree:" => free_kb = Some(val),
            "Buffers:" => buffers_kb = val,
            "Cached:" => cached_kb = val,
            _ => {}
        }
    }
    let total = total_kb.filter(|&v| v > 0)?;
    let avail = avail_kb
        .or_else(|| free_kb.map(|f| f.saturating_add(buffers_kb).saturating_add(cached_kb)))?
        .min(total);
    Some((total.saturating_mul(1024), avail.saturating_mul(1024)))
}

#[cfg(any(target_os = "linux", test))]
fn sample_linux_mem_mb_from(
    meminfo_path: &Path,
    cgroup_root: &Path,
    proc_self_cgroup: Option<&str>,
) -> Option<(u64, u64)> {
    let (host_total_bytes, host_avail_bytes) =
        parse_proc_meminfo(&std::fs::read_to_string(meminfo_path).ok()?)?;
    let host_total_mb = host_total_bytes / MIB;
    if host_total_mb == 0 {
        return None;
    }
    if let Some((limit_bytes, limit_dir)) =
        sys::detect_cgroup_mem_limit(cgroup_root, proc_self_cgroup)
        && limit_bytes < host_total_bytes
        && let Some(current) = std::fs::read_to_string(limit_dir.join("memory.current"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
    {
        let inactive =
            read_key_u64_file(&limit_dir.join("memory.stat"), "inactive_file").unwrap_or(0);
        let total_mb = (limit_bytes / MIB).max(1);
        let used_mb = (current.saturating_sub(inactive) / MIB).min(total_mb);
        return Some((used_mb, total_mb));
    }
    Some((
        (host_total_bytes.saturating_sub(host_avail_bytes) / MIB).min(host_total_mb),
        host_total_mb,
    ))
}

/// Read live host CPU and memory usage over a 100 ms window.
#[cfg(target_os = "macos")]
pub fn sample_host_load(_pool_cpus: &[u32]) -> Option<HostLoad> {
    let prev = read_macos_cpu_ticks()?;
    std::thread::sleep(SAMPLE_WINDOW);
    let cur = read_macos_cpu_ticks()?;
    let (cpu_busy, cpu_total) = diff_mach_cpu_ticks(&prev, &cur)?;
    let (mem_used_mb, mem_total_mb) = sample_macos_mem_mb().unzip();
    Some(HostLoad {
        cpu_busy,
        cpu_total,
        pool_cpu_busy: None,
        pool_cpu_total: None,
        mem_used_mb,
        mem_total_mb,
        scope: LoadScope::Host,
    })
}

#[cfg(any(target_os = "macos", test))]
fn diff_mach_cpu_ticks(prev: &[[u32; 4]], cur: &[[u32; 4]]) -> Option<(f32, u32)> {
    if cur.is_empty() || prev.len() != cur.len() {
        return None;
    }
    let mut busy_sum = 0.0f64;
    let mut any_usable = false;
    for (p, c) in prev.iter().zip(cur.iter()) {
        let busy = c[0].wrapping_sub(p[0]) as u64
            + c[1].wrapping_sub(p[1]) as u64
            + c[3].wrapping_sub(p[3]) as u64;
        let total = busy + c[2].wrapping_sub(p[2]) as u64;
        if total > 0 {
            any_usable = true;
            busy_sum += (busy as f64 / total as f64).clamp(0.0, 1.0);
        }
    }
    let cpu_total = cur.len() as u32;
    any_usable.then(|| (round2(busy_sum.clamp(0.0, cpu_total as f64)), cpu_total))
}

#[cfg(any(target_os = "macos", test))]
fn compute_macos_mem_mb(total_bytes: u64, page_size: u64, pages: [u64; 4]) -> Option<(u64, u64)> {
    let [internal, purgeable, wired, compressed] = pages;
    let total_mb = total_bytes / MIB;
    if page_size == 0 || total_mb == 0 {
        return None;
    }
    let used_pages = (internal as u128)
        .saturating_sub(purgeable as u128)
        .saturating_add(wired as u128)
        .saturating_add(compressed as u128);
    let used_mb =
        (used_pages.saturating_mul(page_size as u128) / MIB as u128).min(total_mb as u128) as u64;
    Some((used_mb, total_mb))
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn mach_host_port() -> libc::mach_port_t {
    static HOST_PORT: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    *HOST_PORT.get_or_init(|| unsafe { libc::mach_host_self() })
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn read_macos_cpu_ticks() -> Option<Vec<[u32; 4]>> {
    let (mut num_cpus, mut info, mut info_cnt) = (0, std::ptr::null_mut(), 0);
    let kr = unsafe {
        libc::host_processor_info(
            mach_host_port(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut num_cpus,
            &mut info,
            &mut info_cnt,
        )
    };
    if kr != libc::KERN_SUCCESS || info.is_null() {
        return None;
    }
    let stride = libc::CPU_STATE_MAX as usize;
    let out = (num_cpus as usize)
        .checked_mul(stride)
        .filter(|&n| n > 0 && info_cnt as usize >= n)
        .map(|needed| {
            let raw = unsafe { std::slice::from_raw_parts(info, needed) };
            raw.chunks_exact(stride)
                .map(|c| {
                    [
                        c[libc::CPU_STATE_USER as usize] as u32,
                        c[libc::CPU_STATE_SYSTEM as usize] as u32,
                        c[libc::CPU_STATE_IDLE as usize] as u32,
                        c[libc::CPU_STATE_NICE as usize] as u32,
                    ]
                })
                .collect()
        });
    if info_cnt > 0 {
        let bytes = info_cnt as usize * std::mem::size_of::<libc::integer_t>();
        unsafe { libc::vm_deallocate(libc::mach_task_self(), info as usize, bytes) };
    }
    out
}

#[cfg(target_os = "macos")]
fn sample_macos_mem_mb() -> Option<(u64, u64)> {
    // Use `vm.pagesize` rather than `sysconf(_SC_PAGESIZE)` so Rosetta 2 matches kernel pages.
    let page_size = u64::from(crate::sys::sysctl_u32("vm.pagesize").filter(|&p| p > 0)?);
    let total_bytes = crate::sys::sysctl_u64("hw.memsize")?;
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let kr = unsafe {
        libc::host_statistics64(
            mach_host_port(),
            libc::HOST_VM_INFO64,
            (&mut stats as *mut libc::vm_statistics64).cast::<libc::integer_t>(),
            &mut count,
        )
    };
    if kr != libc::KERN_SUCCESS || count < libc::HOST_VM_INFO64_COUNT {
        return None;
    }
    compute_macos_mem_mb(
        total_bytes,
        page_size,
        [
            stats.internal_page_count as u64,
            stats.purgeable_count as u64,
            stats.wire_count as u64,
            stats.compressor_page_count as u64,
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rationd-load-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_fixture(base: &Path, rel: &str, content: &str) {
        let p = base.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn proc_stat_handles_sparse_cpus_guest_steal_iowait_and_subset_scope() {
        let sample1 = "\
cpu  9999 0 9999 9999 0 0 0 0 0 0
cpu0 100 10 20 800 50 5 5 10 40 5
cpu2 200 0 50 750 0 0 0 0 100 0
cpu5 0 0 0 1000 100 0 0 0 0 0
";
        let sample2 = "\
cpu  19999 0 19999 19999 0 0 0 0 0 0
cpu0 140 10 30 840 50 5 5 20 80 5
cpu2 300 0 50 750 0 0 0 0 200 0
cpu5 0 0 0 1100 90 0 0 0 0 0
";
        let p1 = parse_proc_stat(sample1);
        let p2 = parse_proc_stat(sample2);

        let (busy, total, scope, per_cpu) = diff_proc_stat(&p1, &p2, &[]).unwrap();
        assert_eq!(total, 3);
        assert_eq!(scope, LoadScope::Host);
        assert!((busy - 1.60).abs() < 1e-4, "busy={busy}");
        assert!((sum_cpu_busy(&per_cpu, &[0, 5]) - 0.60).abs() < 1e-4);

        let (sub_busy, sub_total, sub_scope, _) = diff_proc_stat(&p1, &p2, &[0, 5]).unwrap();
        assert_eq!(sub_total, 2);
        assert_eq!(sub_scope, LoadScope::Container);
        assert!((sub_busy - 0.60).abs() < 1e-4);

        assert!(diff_proc_stat(&p1, &p1, &[]).is_none());
    }

    #[test]
    fn cgroup_v2_cpu_and_memory_fixtures_and_v1_fallback() {
        let root = test_temp_dir("cgv2");
        let cg = root.join("cgroup");
        write_fixture(&cg, "parent/cpu.max", "400000 100000\n");
        write_fixture(&cg, "parent/cpu.stat", "usage_usec 1000000\n");
        write_fixture(&cg, "parent/child/cpu.max", "250000 100000\n");
        write_fixture(&cg, "parent/child/cpu.stat", "usage_usec 500000\n");

        let (total, stat_path) =
            detect_cgroup_v2_cpu_quota(&cg, Some("0::/parent/child\n")).unwrap();
        assert_eq!(total, 3);
        assert_eq!(stat_path, cg.join("parent/child/cpu.stat"));

        let meminfo = root.join("meminfo");
        std::fs::write(
            &meminfo,
            "MemTotal:       16777216 kB\nMemAvailable:    8388608 kB\n",
        )
        .unwrap();
        write_fixture(&cg, "parent/memory.max", &(4 * 1024 * MIB).to_string());
        write_fixture(&cg, "parent/memory.current", &(2 * 1024 * MIB).to_string());
        write_fixture(
            &cg,
            "parent/memory.stat",
            &format!("inactive_file {}\n", 512 * MIB),
        );
        let (used, limit) =
            sample_linux_mem_mb_from(&meminfo, &cg, Some("0::/parent/child\n")).unwrap();
        assert_eq!((used, limit), (1536, 4096));

        // Cgroup v1 falls back to host /proc/meminfo.
        let v1_cg = root.join("cgv1");
        write_fixture(
            &v1_cg,
            "memory/pod/memory.limit_in_bytes",
            &(2 * 1024 * MIB).to_string(),
        );
        write_fixture(
            &v1_cg,
            "memory/pod/memory.usage_in_bytes",
            &(1024 * MIB).to_string(),
        );
        let (v1_used, v1_total) =
            sample_linux_mem_mb_from(&meminfo, &v1_cg, Some("4:memory:/pod\n")).unwrap();
        assert_eq!((v1_used, v1_total), (8192, 16384));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn macos_cpu_and_mem_math() {
        let prev = vec![[u32::MAX - 10, 100, u32::MAX - 5, 0], [50, 50, 900, 0]];
        let cur = vec![[39, 100, 44, 0], [50, 50, 1000, 0]];
        let (busy, total) = diff_mach_cpu_ticks(&prev, &cur).unwrap();
        assert_eq!(total, 2);
        assert!((busy - 0.50).abs() < 1e-4);
        assert!(diff_mach_cpu_ticks(&prev, &prev).is_none());

        let gib = 1024 * MIB;
        assert_eq!(
            compute_macos_mem_mb(16 * gib, 4096, [1_500_000, 200_000, 500_000, 200_000]),
            Some((7812, 16384))
        );
        assert_eq!(
            compute_macos_mem_mb(32 * gib, 16384, [50, 200, 1024, 1024]),
            Some((32, 32768))
        );
    }

    #[test]
    fn external_busy_warning_rule_and_scopes() {
        let mk = |busy: f32, total: u32, scope: LoadScope| HostLoad {
            cpu_busy: busy,
            cpu_total: total,
            pool_cpu_busy: None,
            pool_cpu_total: None,
            mem_used_mb: None,
            mem_total_mb: None,
            scope,
        };

        assert!(external_busy_warning(&mk(0.24, 1, LoadScope::Host)).is_none());
        assert!(external_busy_warning(&mk(0.25, 1, LoadScope::Host)).is_some());
        assert!(external_busy_warning(&mk(0.99, 4, LoadScope::Container)).is_none());
        assert_eq!(
            external_busy_warning(&mk(1.50, 4, LoadScope::Container)).unwrap(),
            "container is busy (1.5/4 CPUs active; --exclusive only serializes ration jobs)"
        );
        assert!(external_busy_warning(&mk(3.99, 16, LoadScope::Host)).is_none());
        assert!(external_busy_warning(&mk(4.00, 16, LoadScope::Host)).is_some());
        assert!(external_busy_warning(&mk(3.99, 32, LoadScope::Host)).is_none());
        assert!(external_busy_warning(&mk(4.00, 32, LoadScope::Host)).is_some());
        assert!(external_busy_warning(&mk(6.39, 64, LoadScope::Host)).is_none());
        assert!(external_busy_warning(&mk(6.40, 64, LoadScope::Host)).is_some());
        assert!(external_busy_warning(&mk(25.5, 256, LoadScope::Host)).is_none());
        assert!(external_busy_warning(&mk(25.6, 256, LoadScope::Host)).is_some());

        let mut pooled = mk(100.0, 256, LoadScope::Host);
        pooled.pool_cpu_busy = Some(3.9);
        pooled.pool_cpu_total = Some(16);
        assert!(external_busy_warning(&pooled).is_none());
        pooled.pool_cpu_busy = Some(4.0);
        assert_eq!(
            external_busy_warning(&pooled).unwrap(),
            "cpu_pool is busy (4.0/16 CPUs active; --exclusive only serializes ration jobs)"
        );

        let full_pool = HostLoad {
            cpu_busy: 26.0,
            cpu_total: 256,
            pool_cpu_busy: Some(26.0),
            pool_cpu_total: Some(256),
            mem_used_mb: None,
            mem_total_mb: None,
            scope: LoadScope::Host,
        };
        assert_eq!(
            external_busy_warning(&full_pool).unwrap(),
            "host is busy (26.0/256 CPUs active; --exclusive only serializes ration jobs)"
        );
    }

    #[test]
    fn live_sample_host_load_returns_valid_reading() {
        let load = sample_host_load(&[]).expect("live load sample failed");
        assert!(load.cpu_total > 0);
        assert!(load.cpu_busy >= 0.0 && load.cpu_busy <= load.cpu_total as f32);
        assert!(load.mem_total_mb.is_some_and(|t| t > 0));
        if let (Some(used), Some(total)) = (load.mem_used_mb, load.mem_total_mb) {
            assert!(used <= total);
        }
    }
}
