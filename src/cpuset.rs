use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

const MAX_CPU_ID: u32 = 65_535;

/// Parse a Linux-style CPU list (e.g. `"0-63"`, `"0-7,16-23"`, `"0-15:2"`).
pub fn parse_cpulist(spec: &str) -> Result<Vec<u32>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty cpu list".to_string());
    }

    let mut set = BTreeSet::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (range_part, step) = if let Some((r, s)) = part.split_once(':') {
            let step: u32 = s
                .trim()
                .parse()
                .map_err(|_| format!("invalid stride '{s}' in cpu list '{spec}'"))?;
            if step == 0 {
                return Err(format!("stride must be >= 1 in cpu list '{spec}'"));
            }
            (r.trim(), step)
        } else {
            (part, 1)
        };

        if let Some((start_s, end_s)) = range_part.split_once('-') {
            let start: u32 = start_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid cpu id '{start_s}' in '{spec}'"))?;
            let end: u32 = end_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid cpu id '{end_s}' in '{spec}'"))?;
            if start > end {
                return Err(format!("inverted cpu range '{start}-{end}' in '{spec}'"));
            }
            if end > MAX_CPU_ID {
                return Err(format!(
                    "cpu id {end} exceeds maximum supported id ({MAX_CPU_ID}) in '{spec}'"
                ));
            }
            let mut cpu = start;
            while cpu <= end {
                set.insert(cpu);
                match cpu.checked_add(step) {
                    Some(next) => cpu = next,
                    None => break,
                }
            }
        } else {
            let cpu: u32 = range_part
                .parse()
                .map_err(|_| format!("invalid cpu id '{range_part}' in '{spec}'"))?;
            if cpu > MAX_CPU_ID {
                return Err(format!(
                    "cpu id {cpu} exceeds maximum supported id ({MAX_CPU_ID}) in '{spec}'"
                ));
            }
            set.insert(cpu);
        }
    }

    if set.is_empty() {
        return Err(format!("cpu list '{spec}' resolved to no CPUs"));
    }
    Ok(set.into_iter().collect())
}

/// Format a list of CPU IDs into compact Linux cpulist notation (e.g. `"0-15,32-39"`).
pub fn format_cpulist(cpus: &[u32]) -> String {
    if cpus.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<u32> = cpus.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut ranges = Vec::new();
    let mut start = sorted[0];
    let mut prev = sorted[0];

    for &cpu in &sorted[1..] {
        if cpu == prev + 1 {
            prev = cpu;
        } else {
            push_range(&mut ranges, start, prev);
            start = cpu;
            prev = cpu;
        }
    }
    push_range(&mut ranges, start, prev);
    ranges.join(",")
}

fn push_range(out: &mut Vec<String>, start: u32, end: u32) {
    if start == end {
        out.push(start.to_string());
    } else {
        out.push(format!("{start}-{end}"));
    }
}

/// Sentinel LLC key used when cache topology is unknown or not shared across physical cores.
pub const UNKNOWN_LLC: u32 = u32::MAX;

/// Hardware topology grouping keys for one logical CPU in a [`CpuPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTopo {
    pub cpu: u32,
    /// Shared last-level cache domain key (typically the lowest CPU ID in `shared_cpu_list`),
    /// or [`UNKNOWN_LLC`] when unavailable.
    pub llc: u32,
    /// Physical core key (typically the lowest CPU ID in `thread_siblings_list`).
    pub core: u32,
}

#[derive(Debug, Clone)]
struct CoreGroup {
    /// Indices into `CpuPool::cpus` / `CpuPool::in_use`, sorted by ascending CPU ID.
    slots: Vec<usize>,
}

#[derive(Debug, Clone)]
struct LlcGroup {
    cores: Vec<CoreGroup>,
    total_slots: usize,
}

/// Tracks a pool of concrete CPU IDs and allocates disjoint slices,
/// spreading independent jobs across L3 cache domains while keeping each job
/// compact within the fewest L3 domains and preferring idle physical cores over SMT siblings.
#[derive(Debug, Clone)]
pub struct CpuPool {
    cpus: Vec<u32>,
    in_use: Vec<bool>,
    llcs: Vec<LlcGroup>,
}

impl CpuPool {
    /// Create a flat CPU pool with no hardware cache/SMT topology (single domain, 1 CPU per core).
    #[cfg(test)]
    pub fn new(cpus: Vec<u32>) -> Self {
        Self::with_topology(cpus, &[])
    }

    /// Create a CPU pool grouped by hardware LLC and physical-core topology.
    /// Any CPU omitted from `topo` falls back to `(UNKNOWN_LLC, cpu)`.
    /// CPUs sharing a physical `core` key are always kept in the same LLC group.
    pub fn with_topology(mut cpus: Vec<u32>, topo: &[CpuTopo]) -> Self {
        cpus.sort_unstable();
        cpus.dedup();
        let len = cpus.len();
        let topo_by_cpu: BTreeMap<u32, (u32, u32)> =
            topo.iter().map(|t| (t.cpu, (t.llc, t.core))).collect();

        // Group by physical core first so partial cache info can never split SMT siblings.
        let mut by_core: BTreeMap<u32, (u32, Vec<usize>)> = BTreeMap::new();
        for (idx, &cpu) in cpus.iter().enumerate() {
            let (llc, core) = topo_by_cpu.get(&cpu).copied().unwrap_or((UNKNOWN_LLC, cpu));
            let entry = by_core.entry(core).or_insert((UNKNOWN_LLC, Vec::new()));
            if llc != UNKNOWN_LLC && (entry.0 == UNKNOWN_LLC || llc < entry.0) {
                entry.0 = llc;
            }
            entry.1.push(idx);
        }

        let mut by_llc: BTreeMap<u32, Vec<CoreGroup>> = BTreeMap::new();
        for (llc, slots) in by_core.into_values() {
            by_llc.entry(llc).or_default().push(CoreGroup { slots });
        }

        let mut llcs: Vec<(usize, LlcGroup)> = by_llc
            .into_values()
            .map(|mut cores| {
                cores.sort_by_key(|c| c.slots[0]);
                let first_slot = cores[0].slots[0];
                let total_slots = cores.iter().map(|c| c.slots.len()).sum();
                (first_slot, LlcGroup { cores, total_slots })
            })
            .collect();
        llcs.sort_by_key(|(first_slot, _)| *first_slot);

        Self {
            cpus,
            in_use: vec![false; len],
            llcs: llcs.into_iter().map(|(_, g)| g).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.cpus.is_empty()
    }

    pub fn cpus(&self) -> &[u32] {
        &self.cpus
    }

    pub fn len(&self) -> usize {
        self.cpus.len()
    }

    fn is_core_idle(&self, core: &CoreGroup) -> bool {
        core.slots.iter().all(|&s| !self.in_use[s])
    }

    fn llc_idle_cores(&self, llc_idx: usize) -> usize {
        self.llcs[llc_idx]
            .cores
            .iter()
            .filter(|c| self.is_core_idle(c))
            .count()
    }

    fn llc_used_slots(&self, llc_idx: usize) -> usize {
        self.llcs[llc_idx]
            .cores
            .iter()
            .flat_map(|c| c.slots.iter())
            .filter(|&&s| self.in_use[s])
            .count()
    }

    fn llc_free_slots(&self, llc_idx: usize) -> usize {
        self.llcs[llc_idx].total_slots - self.llc_used_slots(llc_idx)
    }

    fn llc_load(&self, llc_idx: usize) -> u64 {
        ((self.llc_used_slots(llc_idx) as u64) << 32) / (self.llcs[llc_idx].total_slots as u64)
    }

    fn take_idle_cores_from_llc(
        &mut self,
        llc_idx: usize,
        take: usize,
        out: &mut Vec<u32>,
        claimed_cores: &mut Vec<(usize, usize)>,
    ) {
        if take == 0 {
            return;
        }
        // 1. First-fit contiguous run of `take` idle physical cores inside this LLC.
        let mut run_start = 0;
        let mut run_len = 0;
        let core_count = self.llcs[llc_idx].cores.len();
        for ci in 0..core_count {
            if self.is_core_idle(&self.llcs[llc_idx].cores[ci]) {
                if run_len == 0 {
                    run_start = ci;
                }
                run_len += 1;
                if run_len == take {
                    for ci2 in run_start..run_start + take {
                        let slot = self.llcs[llc_idx].cores[ci2].slots[0];
                        self.in_use[slot] = true;
                        out.push(self.cpus[slot]);
                        claimed_cores.push((llc_idx, ci2));
                    }
                    return;
                }
            } else {
                run_len = 0;
            }
        }

        // 2. Fallback: lowest `take` idle physical cores in this LLC.
        let mut rem = take;
        for ci in 0..core_count {
            if self.is_core_idle(&self.llcs[llc_idx].cores[ci]) {
                let slot = self.llcs[llc_idx].cores[ci].slots[0];
                self.in_use[slot] = true;
                out.push(self.cpus[slot]);
                claimed_cores.push((llc_idx, ci));
                rem -= 1;
                if rem == 0 {
                    break;
                }
            }
        }
    }

    fn take_free_slots_from_llc(&mut self, llc_idx: usize, mut take: usize, out: &mut Vec<u32>) {
        // Fill least-occupied cores breadth-first so SMT4+ spreads overflow evenly across cores.
        while take > 0 {
            let min_used = self.llcs[llc_idx]
                .cores
                .iter()
                .filter(|c| c.slots.iter().any(|&s| !self.in_use[s]))
                .map(|c| c.slots.iter().filter(|&&s| self.in_use[s]).count())
                .min();
            let Some(min_used) = min_used else {
                break;
            };
            let core_count = self.llcs[llc_idx].cores.len();
            for ci in 0..core_count {
                if take == 0 {
                    break;
                }
                let slots = &self.llcs[llc_idx].cores[ci].slots;
                let used = slots.iter().filter(|&&s| self.in_use[s]).count();
                if used == min_used
                    && let Some(&slot) = slots.iter().find(|&&s| !self.in_use[s])
                {
                    self.in_use[slot] = true;
                    out.push(self.cpus[slot]);
                    take -= 1;
                }
            }
        }
    }

    fn take_free_slots_from_llcs(
        &mut self,
        candidates: &[usize],
        mut take: usize,
        out: &mut Vec<u32>,
    ) -> usize {
        if take == 0 || candidates.is_empty() {
            return take;
        }
        if let Some(&best_llc) = candidates
            .iter()
            .filter(|&&i| self.llc_free_slots(i) >= take)
            .min_by_key(|&&i| (self.llc_load(i), self.llc_free_slots(i), i))
        {
            self.take_free_slots_from_llc(best_llc, take, out);
            return 0;
        }
        let mut order: Vec<usize> = candidates.to_vec();
        order.sort_by_key(|&i| (Reverse(self.llc_free_slots(i)), self.llc_load(i), i));
        for llc_idx in order {
            if take == 0 {
                break;
            }
            let grab = take.min(self.llc_free_slots(llc_idx));
            self.take_free_slots_from_llc(llc_idx, grab, out);
            take -= grab;
        }
        take
    }

    /// Allocate up to `count` disjoint CPUs from the pool:
    /// 1. Claim idle physical cores first (avoiding SMT siblings while any physical core is free):
    ///    - If one or more LLCs fit the request, pick the least-loaded fitting LLC.
    ///    - Otherwise drain LLCs by most idle cores descending to span the fewest LLCs.
    /// 2. If more slots are still needed (SMT overflow), claim siblings on cores this job just
    ///    took first (round-robin across cores), then stay within LLCs this job already occupies
    ///    before spilling to other LLCs.
    pub fn allocate(&mut self, count: usize) -> Vec<u32> {
        let total_free = self.in_use.iter().filter(|&&u| !u).count();
        let target = count.min(total_free);
        if target == 0 {
            return Vec::new();
        }

        let mut out = Vec::with_capacity(target);
        let mut claimed_cores = Vec::new();

        // Phase 1: dedicated idle physical cores.
        let total_idle_cores: usize = (0..self.llcs.len()).map(|i| self.llc_idle_cores(i)).sum();
        let phys_target = target.min(total_idle_cores);
        if phys_target > 0 {
            if let Some(best_llc) = (0..self.llcs.len())
                .filter(|&i| self.llc_idle_cores(i) >= phys_target)
                .min_by_key(|&i| (self.llc_load(i), self.llc_idle_cores(i), i))
            {
                self.take_idle_cores_from_llc(best_llc, phys_target, &mut out, &mut claimed_cores);
            } else {
                let mut order: Vec<usize> = (0..self.llcs.len()).collect();
                order.sort_by_key(|&i| (Reverse(self.llc_idle_cores(i)), self.llc_load(i), i));
                let mut rem = phys_target;
                for llc_idx in order {
                    if rem == 0 {
                        break;
                    }
                    let take = rem.min(self.llc_idle_cores(llc_idx));
                    self.take_idle_cores_from_llc(llc_idx, take, &mut out, &mut claimed_cores);
                    rem -= take;
                }
            }
        }

        // Phase 2: SMT overflow (only once every physical core in the pool is busy).
        let mut smt_rem = target - out.len();
        if smt_rem > 0 && !claimed_cores.is_empty() {
            // 2a. Prefer siblings on physical cores this job already owns (round-robin for SMT4+).
            loop {
                let mut progressed = false;
                for &(llc_idx, core_idx) in &claimed_cores {
                    if smt_rem == 0 {
                        break;
                    }
                    let slots = &self.llcs[llc_idx].cores[core_idx].slots;
                    if let Some(&slot) = slots.iter().find(|&&s| !self.in_use[s]) {
                        self.in_use[slot] = true;
                        out.push(self.cpus[slot]);
                        smt_rem -= 1;
                        progressed = true;
                    }
                }
                if !progressed || smt_rem == 0 {
                    break;
                }
            }
        }
        if smt_rem > 0 && !claimed_cores.is_empty() {
            // 2b. Stay inside LLCs this job already occupies before opening another LLC.
            let mut claimed_llcs: Vec<usize> = claimed_cores.iter().map(|&(llc, _)| llc).collect();
            claimed_llcs.sort_unstable();
            claimed_llcs.dedup();
            smt_rem = self.take_free_slots_from_llcs(&claimed_llcs, smt_rem, &mut out);
        }
        if smt_rem > 0 {
            // 2c. Global overflow across remaining LLCs.
            let all_llcs: Vec<usize> = (0..self.llcs.len()).collect();
            let _ = self.take_free_slots_from_llcs(&all_llcs, smt_rem, &mut out);
        }

        out.sort_unstable();
        out
    }

    pub fn release(&mut self, assigned: &[u32]) {
        for &cpu in assigned {
            if let Ok(idx) = self.cpus.binary_search(&cpu) {
                self.in_use[idx] = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_cpulists() {
        assert_eq!(parse_cpulist("0-3").unwrap(), vec![0, 1, 2, 3]);
        assert_eq!(
            parse_cpulist("0-2,8,10-12").unwrap(),
            vec![0, 1, 2, 8, 10, 11, 12]
        );
        assert_eq!(parse_cpulist("0-6:2").unwrap(), vec![0, 2, 4, 6]);
        assert_eq!(format_cpulist(&[0, 1, 2, 8, 10, 11, 12]), "0-2,8,10-12");
        assert_eq!(format_cpulist(&[5]), "5");
        assert!(parse_cpulist("").is_err());
        assert!(parse_cpulist("10-5").is_err());
        assert!(parse_cpulist("0-4:0").is_err());
    }

    #[test]
    fn pool_prefers_contiguous_and_handles_fragmentation() {
        let mut pool = CpuPool::new((0..16).collect());
        let a = pool.allocate(4);
        let b = pool.allocate(4);
        let c = pool.allocate(4);
        assert_eq!(a, vec![0, 1, 2, 3]);
        assert_eq!(b, vec![4, 5, 6, 7]);
        assert_eq!(c, vec![8, 9, 10, 11]);

        // Release middle and end -> [4..8] and [12..16] are free (8 cores total, fragmented).
        pool.release(&b);
        let d = pool.allocate(4);
        assert_eq!(d, vec![4, 5, 6, 7]); // Contiguous hole reused cleanly.

        pool.release(&a); // [0..4] free, [12..16] free -> 8 cores fragmented.
        let e = pool.allocate(8);
        assert_eq!(e, vec![0, 1, 2, 3, 12, 13, 14, 15]);
        pool.release(&e);
        pool.release(&c);
        pool.release(&d);
        assert_eq!(pool.allocate(16), (0..16).collect::<Vec<_>>());
    }

    #[test]
    fn epyc_topology_spreads_across_llcs_and_packs_multi_core_jobs() {
        // 8 CCDs x 8 physical cores (0-63).
        let cpus: Vec<u32> = (0..64).collect();
        let topo: Vec<CpuTopo> = cpus
            .iter()
            .map(|&c| CpuTopo {
                cpu: c,
                llc: (c / 8) * 8,
                core: c,
            })
            .collect();
        let mut pool = CpuPool::with_topology(cpus.clone(), &topo);

        // Seven 1-core jobs spread one per CCD (0, 8, 16, 24, 32, 40, 48).
        let singles: Vec<Vec<u32>> = (0..7).map(|_| pool.allocate(1)).collect();
        assert_eq!(
            singles,
            vec![
                vec![0],
                vec![8],
                vec![16],
                vec![24],
                vec![32],
                vec![40],
                vec![48],
            ]
        );

        // Next 8-core job claims the remaining empty CCD 7 (56-63) whole.
        let ccd7 = pool.allocate(8);
        assert_eq!(ccd7, (56..64).collect::<Vec<_>>());
        pool.release(&ccd7);

        // 8th 1-core job fills CCD 7, 9th balances onto CCD 0 (2nd core on CCD 0),
        // then an 8-core job spans the minimum 2 CCDs (7 from CCD 1 + 1 from CCD 2).
        let s8 = pool.allocate(1);
        assert_eq!(s8, vec![56]);
        let s9 = pool.allocate(1);
        assert_eq!(s9, vec![1]);
        let span = pool.allocate(8);
        assert_eq!(span, vec![9, 10, 11, 12, 13, 14, 15, 17]);

        // Fresh pool: one 1-core job on CCD 0, then 16-core job gets clean CCD 1 + CCD 2 (8-23).
        let mut pool2 = CpuPool::with_topology(cpus.clone(), &topo);
        assert_eq!(pool2.allocate(1), vec![0]);
        assert_eq!(pool2.allocate(16), (8..24).collect::<Vec<_>>());

        // Idle pool: 16-core job gets CCD 0 + CCD 1 (0-15).
        let mut pool3 = CpuPool::with_topology(cpus, &topo);
        assert_eq!(pool3.allocate(16), (0..16).collect::<Vec<_>>());
    }

    #[test]
    fn smt_topology_prefers_idle_physical_cores_and_self_overflows() {
        // 2 CCDs x 8 cores x 2 SMT threads (EPYC numbering: 0-15 + 128-143).
        let cpus: Vec<u32> = (0..16).chain(128..144).collect();
        let topo: Vec<CpuTopo> = cpus
            .iter()
            .map(|&c| {
                let phys = if c < 128 { c } else { c - 128 };
                CpuTopo {
                    cpu: c,
                    llc: (phys / 8) * 8,
                    core: phys,
                }
            })
            .collect();
        let mut pool = CpuPool::with_topology(cpus, &topo);
        // 16-core job takes all 16 physical cores across 2 CCDs, never SMT siblings.
        assert_eq!(pool.allocate(16), (0..16).collect::<Vec<_>>());

        // Single CCD with SMT (0-7 + 128-135): overflow prefers job's own claimed cores' siblings.
        let ccd_cpus: Vec<u32> = (0..8).chain(128..136).collect();
        let ccd_topo: Vec<CpuTopo> = ccd_cpus
            .iter()
            .map(|&c| CpuTopo {
                cpu: c,
                llc: 0,
                core: if c < 128 { c } else { c - 128 },
            })
            .collect();
        let mut ccd = CpuPool::with_topology(ccd_cpus, &ccd_topo);
        let a = ccd.allocate(6);
        assert_eq!(a, vec![0, 1, 2, 3, 4, 5]);
        let b = ccd.allocate(4);
        assert_eq!(b, vec![6, 7, 134, 135]);

        // Interleaved Intel SMT numbering: (0,1), (2,3), (4,5), (6,7).
        let intel_cpus: Vec<u32> = (0..8).collect();
        let intel_topo: Vec<CpuTopo> = intel_cpus
            .iter()
            .map(|&c| CpuTopo {
                cpu: c,
                llc: 0,
                core: c & !1,
            })
            .collect();
        let mut intel = CpuPool::with_topology(intel_cpus, &intel_topo);
        let p = intel.allocate(4);
        assert_eq!(p, vec![0, 2, 4, 6]);
        let s = intel.allocate(2);
        assert_eq!(s, vec![1, 3]);
        // Release primary threads; cores 0 & 2 still have busy siblings 1 & 3, so next job skips them.
        intel.release(&p);
        assert_eq!(intel.allocate(2), vec![4, 6]);
    }

    #[test]
    fn asymmetric_llcs_spread_by_load_and_preserve_full_ccd() {
        // Partial CCD 0 (4-7) + full CCD 1 (8-15).
        let cpus: Vec<u32> = (4..16).collect();
        let topo: Vec<CpuTopo> = cpus
            .iter()
            .map(|&c| CpuTopo {
                cpu: c,
                llc: (c / 8) * 8,
                core: c,
            })
            .collect();
        let mut pool = CpuPool::with_topology(cpus, &topo);
        // First 1-core job takes tighter empty CCD 0, keeping full 8-core CCD 1 intact.
        let j1 = pool.allocate(1);
        assert_eq!(j1, vec![4]);
        // Second 1-core job spreads to empty CCD 1 instead of packing onto CCD 0.
        let j2 = pool.allocate(1);
        assert_eq!(j2, vec![8]);
        pool.release(&j2);
        // 8-core job still fits cleanly inside CCD 1.
        assert_eq!(pool.allocate(8), (8..16).collect::<Vec<_>>());
    }

    #[test]
    fn multi_llc_smt_overflow_stays_within_claimed_llcs() {
        // 2 LLCs x 2 SMT2 cores: (0,1),(2,3) and (4,5),(6,7).
        let cpus: Vec<u32> = (0..8).collect();
        let topo: Vec<CpuTopo> = cpus
            .iter()
            .map(|&c| CpuTopo {
                cpu: c,
                llc: (c / 4) * 4,
                core: c & !1,
            })
            .collect();
        let mut pool = CpuPool::with_topology(cpus, &topo);
        assert_eq!(pool.allocate(2), vec![0, 2]);
        assert_eq!(pool.allocate(1), vec![4]);
        // 3rd job claims idle core 6 + sibling 7, then stays in LLC 1 (slot 5) instead of LLC 0.
        assert_eq!(pool.allocate(3), vec![5, 6, 7]);

        // 2 CCDs x 8 SMT2 cores; CCD 0 has 8/16 busy, CCD 1 has 7/16 busy.
        let epyc_cpus: Vec<u32> = (0..16).chain(128..144).collect();
        let epyc_topo: Vec<CpuTopo> = epyc_cpus
            .iter()
            .map(|&c| {
                let phys = if c < 128 { c } else { c - 128 };
                CpuTopo {
                    cpu: c,
                    llc: (phys / 8) * 8,
                    core: phys,
                }
            })
            .collect();
        let mut epyc = CpuPool::with_topology(epyc_cpus, &epyc_topo);
        assert_eq!(epyc.allocate(8), (0..8).collect::<Vec<_>>());
        assert_eq!(epyc.allocate(7), (8..15).collect::<Vec<_>>());
        // 4-CPU job takes core 15 + sibling 143 + two more slots in CCD 1 (never spilling to CCD 0).
        let overflow = epyc.allocate(4);
        assert_eq!(overflow, vec![15, 136, 137, 143]);

        // VM layout (UNKNOWN_LLC with SMT2 siblings): still separates physical cores first.
        let vm_topo: Vec<CpuTopo> = (0..8)
            .map(|c| CpuTopo {
                cpu: c,
                llc: UNKNOWN_LLC,
                core: c & !1,
            })
            .collect();
        let mut vm = CpuPool::with_topology((0..8).collect(), &vm_topo);
        assert_eq!(vm.allocate(4), vec![0, 2, 4, 6]);

        // Partial CpuTopo where sibling 0 has UNKNOWN_LLC and sibling 1 has llc=0 stays paired.
        let partial_topo = vec![
            CpuTopo {
                cpu: 0,
                llc: UNKNOWN_LLC,
                core: 0,
            },
            CpuTopo {
                cpu: 1,
                llc: 0,
                core: 0,
            },
            CpuTopo {
                cpu: 2,
                llc: 0,
                core: 2,
            },
            CpuTopo {
                cpu: 3,
                llc: 0,
                core: 2,
            },
        ];
        let mut partial = CpuPool::with_topology(vec![0, 1, 2, 3], &partial_topo);
        assert_eq!(partial.allocate(2), vec![0, 2]);
    }

    #[test]
    fn smt4_overflow_spreads_breadth_first_across_cores() {
        // 4 physical cores x 4 SMT threads: (0..4), (4..8), (8..12), (12..16).
        let cpus: Vec<u32> = (0..16).collect();
        let topo: Vec<CpuTopo> = cpus
            .iter()
            .map(|&c| CpuTopo {
                cpu: c,
                llc: 0,
                core: (c / 4) * 4,
            })
            .collect();

        // 6 threads across 4 SMT4 cores -> 2/2/1/1, not 3/1/1/1.
        let mut pool1 = CpuPool::with_topology(cpus.clone(), &topo);
        assert_eq!(pool1.allocate(6), vec![0, 1, 4, 5, 8, 12]);

        // 8 threads across 4 SMT4 cores -> 2/2/2/2.
        let mut pool2 = CpuPool::with_topology(cpus.clone(), &topo);
        assert_eq!(pool2.allocate(8), vec![0, 1, 4, 5, 8, 9, 12, 13]);

        // After a 4-CPU job occupies 1 thread per core, a 3-CPU overflow spreads 1 per core.
        let mut pool3 = CpuPool::with_topology(cpus, &topo);
        assert_eq!(pool3.allocate(4), vec![0, 4, 8, 12]);
        assert_eq!(pool3.allocate(3), vec![1, 5, 9]);
    }
}
