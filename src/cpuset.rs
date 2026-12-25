use std::collections::BTreeSet;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_cpulists() {
        assert_eq!(parse_cpulist("0-3").unwrap(), vec![0, 1, 2, 3]);
        assert_eq!(
            parse_cpulist("0-3, 8, 10-12").unwrap(),
            vec![0, 1, 2, 3, 8, 10, 11, 12]
        );
        assert_eq!(parse_cpulist("0-6:2").unwrap(), vec![0, 2, 4, 6]);
        assert_eq!(parse_cpulist("3,1,2,1").unwrap(), vec![1, 2, 3]);
        assert!(parse_cpulist("").is_err());
        assert!(parse_cpulist("5-2").is_err());
        assert!(parse_cpulist("0-4:0").is_err());
        assert!(parse_cpulist("0-999999").is_err());

        assert_eq!(format_cpulist(&[]), "");
        assert_eq!(format_cpulist(&[0]), "0");
        assert_eq!(format_cpulist(&[0, 1, 2, 3]), "0-3");
        assert_eq!(format_cpulist(&[0, 1, 2, 5, 7, 8, 9]), "0-2,5,7-9");
    }
}
