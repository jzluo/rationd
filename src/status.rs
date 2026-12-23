use crate::config::format_mem_mb;
use crate::cpuset;
use crate::protocol::{JobId, JobState, JobSummary, LoadScope, StatusSnapshot};
use std::collections::BTreeSet;
use std::io::{self, IsTerminal};

const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const MAGENTA: &str = "\x1b[35m";
const RESET: &str = "\x1b[0m";

// Watch mode uses the alternate screen because terminals rewrap the normal screen on resize, which
// moves lines in and out of scrollback between redraws. The cursor is hidden while active.
pub const ENTER_WATCH_SCREEN: &str = "\x1b[?1049h\x1b[?25l";
pub const LEAVE_WATCH_SCREEN: &str = "\x1b[?25h\x1b[?1049l";
// Synchronized output (DEC mode 2026): ask the terminal to show everything written in between as
// one update.
const BEGIN_SYNC: &str = "\x1b[?2026h";
const END_SYNC: &str = "\x1b[?2026l";

#[derive(Clone, Copy)]
pub struct RenderOpts {
    pub width: Option<usize>,
    pub color: bool,
}

struct Cell {
    text: String,
    style: &'static str,
}

impl Cell {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: "",
        }
    }

    fn styled(text: impl Into<String>, style: &'static str) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Right,
    LeftTrunc,
}

struct Column {
    header: &'static str,
    align: Align,
    cells: Vec<Cell>,
    width: usize,
}

impl Column {
    fn left(header: &'static str, cells: impl IntoIterator<Item = Cell>) -> Self {
        Self::new(header, Align::Left, cells)
    }

    fn right(header: &'static str, cells: impl IntoIterator<Item = Cell>) -> Self {
        Self::new(header, Align::Right, cells)
    }

    fn left_trunc(header: &'static str, cells: impl IntoIterator<Item = Cell>) -> Self {
        Self::new(header, Align::LeftTrunc, cells)
    }

    fn new(header: &'static str, align: Align, cells: impl IntoIterator<Item = Cell>) -> Self {
        let cells: Vec<Cell> = cells.into_iter().collect();
        let mut width = display_width(header);
        for cell in &cells {
            width = width.max(display_width(&cell.text));
        }
        Self {
            header,
            align,
            cells,
            width,
        }
    }
}

struct ShrinkStep {
    header: &'static str,
    min_width: usize,
}

const fn shrink(header: &'static str, min_width: usize) -> ShrinkStep {
    ShrinkStep { header, min_width }
}

pub fn terminal_size() -> Option<(usize, usize)> {
    if !io::stdout().is_terminal() {
        return None;
    }
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    (rc == 0 && ws.ws_col > 0 && ws.ws_row > 0).then_some((ws.ws_col as usize, ws.ws_row as usize))
}

pub fn should_color() -> bool {
    io::stdout().is_terminal()
        && !std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
        && std::env::var("TERM").ok().as_deref() != Some("dumb")
}

pub fn render_connecting(out: &mut String, host: &str, opts: RenderOpts) {
    let header = [
        Cell::styled(sanitize(host), BOLD),
        Cell::styled("  connecting…", DIM),
    ];
    write_line(out, &header, opts);
}

pub fn render_note(out: &mut String, note: &str, opts: RenderOpts) {
    let clean = sanitize(note);
    let budget = opts
        .width
        .map_or(usize::MAX, |width| width.saturating_sub(2).max(2));
    let mut rest = clean.as_str();
    while !rest.is_empty() {
        let (chunk, _) = take_prefix_width(rest, budget);
        let line = Cell::styled(format!("  {}", chunk.trim_end()), DIM);
        write_line(out, &[line], opts);
        rest = rest[chunk.len()..].trim_start();
    }
}

pub fn render_unreachable(out: &mut String, host: &str, err: &str, opts: RenderOpts) {
    let header = [
        Cell::styled(sanitize(host), BOLD),
        Cell::styled(" (unreachable)", RED),
    ];
    write_line(out, &header, opts);
    render_note(out, err, opts);
}

pub fn render_status(
    out: &mut String,
    host: &str,
    snap: &StatusSnapshot,
    now: u64,
    opts: RenderOpts,
) {
    render_header(out, host, snap, opts);
    if !snap.running.is_empty() {
        out.push('\n');
        render_running(out, snap, now, opts);
    }
    if !snap.queued.is_empty() {
        out.push('\n');
        render_queued(out, snap, now, opts);
    }
    if !snap.recent.is_empty() {
        out.push('\n');
        render_recent(out, snap, now, opts);
    }
}

pub fn format_watch_frame(
    frame: &str,
    interval: f64,
    term: Option<(usize, usize)>,
    color: bool,
) -> String {
    let Some((cols, rows)) = term else {
        return format!("{}\n\n", frame.trim_end_matches('\n'));
    };

    let content: Vec<&str> = frame.lines().collect();
    let clipped = content.len() >= rows;
    let shown = if clipped {
        rows.saturating_sub(2)
    } else {
        content.len()
    };

    let mut lines: Vec<String> = content[..shown].iter().map(|s| (*s).to_string()).collect();
    if clipped && rows >= 2 {
        let hidden = content.len() - shown;
        lines.push(format_dim_line(
            &format!("  … {hidden} more lines"),
            cols,
            color,
        ));
    } else if !clipped && content.len() + 2 <= rows {
        lines.push(String::new());
    }
    let footer = format!("refreshing every {interval}s");
    let footer = format_dim_line(&footer, cols, color);
    // The footer is the last line, so clear everything below it too.
    lines.push(format!("\x1b[J{footer}"));

    // Clear each line before writing it, because clearing after a full-width line erases its last
    // character. End at home so shrinking the window doesn't scroll to keep the cursor visible.
    let body = lines.join("\n\x1b[K");
    format!("{BEGIN_SYNC}\x1b[H\x1b[K{body}\x1b[H{END_SYNC}")
}

fn format_dim_line(text: &str, max_width: usize, color: bool) -> String {
    let fitted = truncate_right(text, max_width);
    if color {
        format!("{DIM}{fitted}{RESET}")
    } else {
        fitted
    }
}

fn render_header(out: &mut String, host: &str, snap: &StatusSnapshot, opts: RenderOpts) {
    let (state, state_style) = if snap.daemon_pid == 0 {
        ("  not running", DIM)
    } else if snap.paused {
        ("  paused", YELLOW)
    } else if snap.exclusive_active.is_some() {
        ("  exclusive", MAGENTA)
    } else if snap.running.is_empty() {
        ("  idle", DIM)
    } else {
        ("  active", GREEN)
    };

    let mut summary = vec![
        Cell::styled(sanitize(host), BOLD),
        Cell::styled(state, state_style),
    ];
    if !snap.allow_submit {
        summary.push(Cell::styled("  lease-only", YELLOW));
    }

    summary.push(Cell::styled("  CPU ", DIM));
    summary.push(Cell::plain(format!("{}/{}", snap.used_cpus, snap.max_cpus)));

    let unrationed = snap
        .running
        .iter()
        .filter(|job| !job.mode.is_exclusive() && job.effective_cpus == 0)
        .count();
    if unrationed > 0 {
        summary.push(Cell::styled(format!(" (+{unrationed} unrationed)"), DIM));
    }

    if let Some(max_mem) = snap.max_mem_mb {
        let used = if snap.used_mem_mb == 0 {
            "0".to_string()
        } else {
            format_mem_mb(snap.used_mem_mb)
        };
        summary.push(Cell::styled("  mem ", DIM));
        summary.push(Cell::plain(format!("{used}/{}", format_mem_mb(max_mem))));
    } else if snap.used_mem_mb > 0 {
        summary.push(Cell::styled("  mem ", DIM));
        summary.push(Cell::plain(format_mem_mb(snap.used_mem_mb)));
    }

    match (snap.running.len(), snap.queued.len()) {
        (0, 0) => {}
        (running, 0) => summary.push(Cell::plain(format!("  {running} running"))),
        (0, queued) => summary.push(Cell::plain(format!("  {queued} queued"))),
        (running, queued) => {
            summary.push(Cell::plain(format!("  {running} running, {queued} queued")))
        }
    }
    write_line(out, &summary, opts);

    if let Some(load) = snap.host_load.as_ref() {
        let prefix = match load.scope {
            LoadScope::Container => "container load:",
            LoadScope::Host => "host load:",
        };
        let cpu_busy = if load.cpu_busy.is_finite() && load.cpu_busy > 0.0 {
            load.cpu_busy
        } else {
            0.0
        };
        let cpu_str = format!("{cpu_busy:.1}");
        let mut line = format!("  {prefix} {cpu_str}/{} CPUs", load.cpu_total);
        if let (Some(pb), Some(pt)) = (load.pool_cpu_busy, load.pool_cpu_total) {
            let pb = if pb.is_finite() && pb > 0.0 { pb } else { 0.0 };
            let pb_str = format!("{pb:.1}");
            if pt != load.cpu_total || pb_str != cpu_str {
                line.push_str(&format!(" (pool {pb_str}/{pt})"));
            }
        }
        if let (Some(used), Some(total)) = (load.mem_used_mb, load.mem_total_mb) {
            let used_str = if used == 0 {
                "0".to_string()
            } else {
                format_mem_mb(used)
            };
            line.push_str(&format!(", {used_str}/{} RAM", format_mem_mb(total)));
        }
        write_line(out, &[Cell::styled(line, DIM)], opts);
    }

    let hw = &snap.hardware;
    let cpus = match (
        hw.perflevel0_name.as_deref(),
        hw.perflevel0_cpus,
        hw.perflevel1_name.as_deref(),
        hw.perflevel1_cpus,
    ) {
        (Some(n0), Some(c0), Some(n1), Some(c1)) => {
            format!(
                "{} cores ({c0} {} + {c1} {})",
                hw.total_cpus,
                sanitize(n0),
                sanitize(n1)
            )
        }
        _ => match hw.numa_nodes.filter(|&nodes| nodes > 1) {
            Some(nodes) => format!("{} cores ({nodes} NUMA nodes)", hw.total_cpus),
            None => format!("{} cores", hw.total_cpus),
        },
    };
    let mut details = vec![cpus];
    if let Some(total_mem) = hw.total_mem_mb {
        details.push(format!("{} RAM", format_mem_mb(total_mem)));
    }
    if let Some(pool) = snap.cpu_pool.as_deref() {
        details.push(format!("pool {}", sanitize(pool)));
    }
    if let Some(quota) = snap.cpu_quota.as_deref() {
        let mut text = format!("CPU limits {}", sanitize(quota));
        if let Some(submit_quota) = snap.submit_cpu_quota.as_deref() {
            text.push_str(&format!("; submitted jobs {}", sanitize(submit_quota)));
        }
        details.push(text);
    }
    if snap.daemon_pid == 0 {
        details.push("auto-starts on first job".to_string());
    } else {
        details.push(format!("v{}", sanitize(&snap.version)));
        details.push(format!("up {}", format_duration(snap.uptime_secs)));
    }
    write_line(
        out,
        &[Cell::styled(format!("  {}", details.join(", ")), DIM)],
        opts,
    );
}

fn cpu_cell(job: &JobSummary) -> Cell {
    let style = if job.mode.is_exclusive() {
        MAGENTA
    } else if job.effective_cpus == 0 {
        DIM
    } else {
        ""
    };
    Cell::styled(job.mode.display_short(job.effective_cpus), style)
}

fn format_optional_mem(mem_mb: u64) -> String {
    if mem_mb > 0 {
        format_mem_mb(mem_mb)
    } else {
        String::new()
    }
}

fn format_locks(locks: &[String]) -> String {
    let cleaned: Vec<String> = locks.iter().map(|lock| sanitize(lock)).collect();
    cleaned.join(",")
}

fn render_running(out: &mut String, snap: &StatusSnapshot, now: u64, opts: RenderOpts) {
    let jobs = &snap.running;
    let home = snap.home.as_deref();
    let cols = vec![
        Column::left(
            "RUNNING",
            jobs.iter().map(|j| Cell::plain(format!("#{}", j.id))),
        ),
        Column::right("CPU", jobs.iter().map(cpu_cell)),
        Column::right(
            "MEM",
            jobs.iter()
                .map(|j| Cell::plain(format_optional_mem(j.mem_mb))),
        ),
        Column::left(
            "LOCKS",
            jobs.iter().map(|j| Cell::plain(format_locks(&j.locks))),
        ),
        Column::right(
            "TIME",
            jobs.iter().map(|j| {
                let elapsed = j
                    .started_at
                    .map_or(0, |started| now.saturating_sub(started));
                Cell::plain(format_duration(elapsed))
            }),
        ),
        Column::left(
            "STATE",
            jobs.iter().map(|j| {
                let state = if j.cancelling { "cancelling" } else { "" };
                Cell::styled(state, YELLOW)
            }),
        ),
        Column::left("JOB", jobs.iter().map(|j| Cell::plain(sanitize(&j.label)))),
        // Keep the trailing path segments when narrowing DIR because the end identifies the project.
        Column::left_trunc(
            "DIR",
            jobs.iter()
                .map(|j| Cell::styled(sanitize(&short_cwd(&j.cwd, home)), DIM)),
        ),
        Column::left(
            "CORES",
            jobs.iter()
                .map(|j| Cell::styled(cpuset::format_cpulist(&j.assigned_cpus), DIM)),
        ),
    ];
    let shrink_steps = [
        shrink("DIR", 22),
        shrink("CORES", 14),
        shrink("JOB", 12),
        shrink("DIR", 10),
    ];
    render_table(out, cols, &shrink_steps, opts);
}

fn render_queued(out: &mut String, snap: &StatusSnapshot, now: u64, opts: RenderOpts) {
    let jobs = &snap.queued;
    let active_ids: BTreeSet<JobId> = snap.running.iter().chain(jobs).map(|job| job.id).collect();
    let cols = vec![
        Column::left(
            "QUEUED",
            jobs.iter().map(|j| Cell::plain(format!("#{}", j.id))),
        ),
        Column::right("CPU", jobs.iter().map(cpu_cell)),
        Column::right(
            "MEM",
            jobs.iter()
                .map(|j| Cell::plain(format_optional_mem(j.mem_mb))),
        ),
        Column::right(
            "PRIO",
            jobs.iter().map(|j| {
                let prio = if j.priority != 0 {
                    j.priority.to_string()
                } else {
                    String::new()
                };
                Cell::styled(prio, YELLOW)
            }),
        ),
        Column::left(
            "LOCKS",
            jobs.iter().map(|j| Cell::plain(format_locks(&j.locks))),
        ),
        Column::right(
            "WAIT",
            jobs.iter()
                .map(|j| Cell::plain(format_duration(now.saturating_sub(j.submitted_at)))),
        ),
        Column::left("JOB", jobs.iter().map(|j| Cell::plain(sanitize(&j.label)))),
        Column::left(
            "WAITING ON",
            jobs.iter()
                .map(|j| Cell::styled(format_blocker(j, &active_ids), DIM)),
        ),
    ];
    let shrink_steps = [
        shrink("JOB", 14),
        shrink("WAITING ON", 24),
        shrink("JOB", 6),
    ];
    render_table(out, cols, &shrink_steps, opts);
}

fn render_recent(out: &mut String, snap: &StatusSnapshot, now: u64, opts: RenderOpts) {
    let jobs: Vec<&JobSummary> = snap.recent.iter().take(5).collect();
    let cols = vec![
        Column::left(
            "RECENT",
            jobs.iter().map(|j| Cell::plain(format!("#{}", j.id))),
        ),
        Column::left(
            "RESULT",
            jobs.iter().map(|j| match j.state {
                JobState::Completed => Cell::styled("ok", GREEN),
                JobState::Failed => {
                    let text = match j.exit_code {
                        Some(code) => format!("exit {code}"),
                        None => "failed".to_string(),
                    };
                    Cell::styled(text, RED)
                }
                JobState::Cancelled => Cell::styled("cancelled", YELLOW),
                other => Cell::plain(other.as_str()),
            }),
        ),
        Column::right(
            "TIME",
            jobs.iter().map(|j| {
                let runtime = match (j.started_at, j.finished_at) {
                    (Some(start), Some(end)) => format_duration(end.saturating_sub(start)),
                    _ => "-".to_string(),
                };
                Cell::plain(runtime)
            }),
        ),
        Column::right(
            "ENDED",
            jobs.iter().map(|j| {
                let ended = match j.finished_at {
                    Some(end) => format_ago(now.saturating_sub(end)),
                    None => "-".to_string(),
                };
                Cell::styled(ended, DIM)
            }),
        ),
        Column::left("JOB", jobs.iter().map(|j| Cell::plain(sanitize(&j.label)))),
        Column::left(
            "REASON",
            jobs.iter().map(|j| {
                let reason = j
                    .cancel_reason
                    .as_deref()
                    .filter(|_| j.state == JobState::Cancelled)
                    .map(sanitize)
                    .unwrap_or_default();
                Cell::styled(reason, DIM)
            }),
        ),
    ];
    render_table(out, cols, &[shrink("JOB", 12)], opts);
}

fn render_table(
    out: &mut String,
    mut cols: Vec<Column>,
    shrink_steps: &[ShrinkStep],
    opts: RenderOpts,
) {
    cols.retain(|col| col.header == "JOB" || col.cells.iter().any(|cell| !cell.text.is_empty()));

    if let Some(limit) = opts.width {
        let gaps = 2 * cols.len().saturating_sub(1);
        let total = 2 + cols.iter().map(|col| col.width).sum::<usize>() + gaps;
        let mut excess = total.saturating_sub(limit);
        for step in shrink_steps {
            if excess == 0 {
                break;
            }
            if let Some(col) = cols.iter_mut().find(|col| col.header == step.header) {
                let cut = col.width.saturating_sub(step.min_width).min(excess);
                col.width -= cut;
                excess -= cut;
            }
        }
    }

    let header_cells: Vec<(&str, &'static str)> = cols
        .iter()
        .enumerate()
        .map(|(i, col)| (col.header, if i == 0 { BOLD } else { DIM }))
        .collect();
    emit_table_row(out, &cols, &header_cells, opts);

    let row_count = cols.first().map_or(0, |col| col.cells.len());
    for row_idx in 0..row_count {
        let cells: Vec<(&str, &'static str)> = cols
            .iter()
            .map(|col| (col.cells[row_idx].text.as_str(), col.cells[row_idx].style))
            .collect();
        emit_table_row(out, &cols, &cells, opts);
    }
}

fn emit_table_row(
    out: &mut String,
    cols: &[Column],
    cells: &[(&str, &'static str)],
    opts: RenderOpts,
) {
    let last_nonempty = cells
        .iter()
        .rposition(|(text, _)| !text.is_empty())
        .unwrap_or(0);
    let mut spans = vec![Cell::plain("  ")];
    for (i, &(text, style)) in cells[..=last_nonempty].iter().enumerate() {
        if i > 0 {
            spans.push(Cell::plain("  "));
        }
        let col = &cols[i];
        let fitted = match col.align {
            Align::LeftTrunc => truncate_left(text, col.width),
            _ => truncate_right(text, col.width),
        };
        let pad = col.width.saturating_sub(display_width(&fitted));
        if matches!(col.align, Align::Right) {
            if pad > 0 {
                spans.push(Cell::plain(" ".repeat(pad)));
            }
            spans.push(Cell::styled(fitted, style));
        } else {
            spans.push(Cell::styled(fitted, style));
            if i < last_nonempty && pad > 0 {
                spans.push(Cell::plain(" ".repeat(pad)));
            }
        }
    }
    write_line(out, &spans, opts);
}

fn format_blocker(job: &JobSummary, active_ids: &BTreeSet<JobId>) -> String {
    let Some(waiting) = job.waiting_on.as_deref() else {
        return String::new();
    };
    if waiting.starts_with("dependency #") {
        let mut parts = Vec::new();
        let after = format_active_ids(&job.after, active_ids);
        if !after.is_empty() {
            parts.push(after);
        }
        let after_any = format_active_ids(&job.after_any, active_ids);
        if !after_any.is_empty() {
            parts.push(format!("after-any {after_any}"));
        }
        return parts.join(", ");
    }
    if waiting == "scheduler is paused" {
        "paused".to_string()
    } else if waiting.contains("CPUs in use (") {
        sanitize(waiting.split(" (").next().unwrap_or(waiting))
    } else {
        sanitize(waiting)
    }
}

fn format_active_ids(ids: &[JobId], active_ids: &BTreeSet<JobId>) -> String {
    let mut labels = Vec::new();
    for &id in ids {
        if active_ids.contains(&id) {
            labels.push(format!("#{id}"));
        }
    }
    labels.join(",")
}

fn format_duration(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        3600..86_400 => format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60),
        _ => format!("{}d{:02}h", secs / 86_400, (secs % 86_400) / 3600),
    }
}

fn format_ago(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

fn short_cwd(cwd: &str, home: Option<&str>) -> String {
    if cwd.is_empty() {
        return "-".to_string();
    }
    if let Some(home) = home
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty())
    {
        if cwd == home {
            return "~".to_string();
        }
        if let Some(rest) = cwd.strip_prefix(home)
            && rest.starts_with('/')
        {
            return format!("~{rest}");
        }
    }
    cwd.to_string()
}

fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .filter(|&c| {
            c.is_whitespace()
                || (!c.is_control()
                    && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Approximate terminal cell width for common zero-width and double-width blocks without a
// full Unicode width table.
fn char_width(c: char) -> usize {
    if matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{200B}'..='\u{200D}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{E0100}'..='\u{E01EF}'
    ) {
        0
    } else if matches!(
        c,
        '\u{1100}'..='\u{115F}'
            | '\u{2E80}'..='\u{A4CF}'
            | '\u{A960}'..='\u{A97F}'
            | '\u{AC00}'..='\u{D7A3}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FE10}'..='\u{FE19}'
            | '\u{FE30}'..='\u{FE6F}'
            | '\u{FF00}'..='\u{FF60}'
            | '\u{FFE0}'..='\u{FFE6}'
            | '\u{1F000}'..='\u{1FAFF}'
            | '\u{20000}'..='\u{3FFFF}'
    ) {
        2
    } else {
        1
    }
}

fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

fn take_prefix_width(s: &str, max_width: usize) -> (&str, usize) {
    let mut used = 0;
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let w = char_width(ch);
        if used + w > max_width {
            break;
        }
        used += w;
        end = idx + ch.len_utf8();
    }
    (&s[..end], used)
}

fn truncate_right(s: &str, max_width: usize) -> String {
    if display_width(s) <= max_width {
        return s.to_string();
    }
    let (prefix, _) = take_prefix_width(s, max_width.saturating_sub(1));
    format!("{prefix}…")
}

fn truncate_left(s: &str, max_width: usize) -> String {
    if display_width(s) <= max_width {
        return s.to_string();
    }
    let budget = max_width.saturating_sub(1);
    let mut used = 0;
    let mut kept = Vec::new();
    for ch in s.chars().rev() {
        let w = char_width(ch);
        if used + w > budget {
            break;
        }
        used += w;
        kept.push(ch);
    }
    let tail: String = kept
        .into_iter()
        .rev()
        .skip_while(|&c| char_width(c) == 0)
        .collect();
    format!("…{tail}")
}

fn push_styled(out: &mut String, text: &str, style: &str, color: bool) {
    if color && !style.is_empty() {
        out.push_str(style);
        out.push_str(text);
        out.push_str(RESET);
    } else {
        out.push_str(text);
    }
}

fn write_line(out: &mut String, spans: &[Cell], opts: RenderOpts) {
    let total: usize = spans.iter().map(|cell| display_width(&cell.text)).sum();
    let (mut remaining, ellipsis) = match opts.width {
        Some(limit) if total > limit => (limit.saturating_sub(1), true),
        _ => (total, false),
    };
    let mut last_style = "";
    let mut last_char = None;
    for cell in spans {
        let (slice, used) = take_prefix_width(&cell.text, remaining);
        if !slice.is_empty() {
            push_styled(out, slice, cell.style, opts.color);
            last_style = cell.style;
            last_char = slice.chars().last();
            remaining -= used;
        }
        if slice.len() < cell.text.len() {
            break;
        }
    }
    if ellipsis && last_char != Some('…') {
        push_styled(out, "…", last_style, opts.color);
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ResolvedQos;
    use crate::protocol::{HostLoad, JobOrigin, Mode};
    use crate::sys::HardwareInfo;

    fn sample_job(id: JobId, state: JobState, label: &str) -> JobSummary {
        JobSummary {
            id,
            mode: Mode::Shared { cpus: Some(16) },
            effective_cpus: 16,
            assigned_cpus: Vec::new(),
            mem_mb: 0,
            locks: Vec::new(),
            after: Vec::new(),
            after_any: Vec::new(),
            priority: 0,
            origin: JobOrigin::Managed,
            state,
            label: label.to_string(),
            cwd: "/home/alice".to_string(),
            cmd: label.to_string(),
            pid: None,
            pid_start_time: None,
            submitted_at: 10_000,
            started_at: None,
            finished_at: None,
            exit_code: None,
            cancel_reason: None,
            waiting_on: None,
            cancelling: false,
        }
    }

    fn sample_snapshot() -> StatusSnapshot {
        let mut r1 = sample_job(143, JobState::Running, "cohort-saige-bt");
        r1.assigned_cpus = (16..32).collect();
        r1.mem_mb = 48 * 1024;
        r1.started_at = Some(10_000 - 1736);

        let mut r2 = sample_job(161, JobState::Running, "cohort-pilot-s2-exact-bt");
        r2.assigned_cpus = (0..16).collect();
        r2.mem_mb = 48 * 1024;
        r2.started_at = Some(10_000 - 209);

        let mut q1 = sample_job(163, JobState::Queued, "cohort-orient");
        q1.mem_mb = 30 * 1024;
        q1.submitted_at = 10_000 - 727;
        q1.waiting_on = Some("64/64 CPUs in use (4 running)".to_string());

        let mut q2 = sample_job(164, JobState::Queued, "cohort-s2-score-qt");
        q2.mem_mb = 48 * 1024;
        q2.submitted_at = 10_000 - 727;
        q2.after = vec![163];
        q2.after_any = vec![143];
        q2.waiting_on = Some("dependency #163".to_string());

        let mut h1 = sample_job(172, JobState::Completed, "pm75-outliers");
        h1.started_at = Some(10_000 - 123);
        h1.finished_at = Some(10_000 - 120);
        h1.exit_code = Some(0);

        let mut h2 = sample_job(170, JobState::Failed, "pm75-compare");
        h2.started_at = Some(10_000 - 243);
        h2.finished_at = Some(10_000 - 240);
        h2.exit_code = Some(1);

        let mut h3 = sample_job(169, JobState::Cancelled, "pm75-compare");
        h3.finished_at = Some(10_000 - 300);
        h3.cancel_reason = Some("cancelled by user".to_string());

        StatusSnapshot {
            version: "0.1.0".to_string(),
            daemon_pid: 42,
            hostname: "node1.example.org".to_string(),
            home: Some("/home/alice".to_string()),
            allow_submit: true,
            paused: false,
            uptime_secs: 14_553,
            idle_secs: 600,
            max_cpus: 64,
            default_cpus: None,
            used_cpus: 64,
            max_mem_mb: Some(1_547_289),
            used_mem_mb: 192 * 1024,
            cpu_pool: Some("0-63".to_string()),
            cpu_quota: None,
            submit_cpu_quota: None,
            held_locks: Vec::new(),
            exclusive_active: None,
            shared_qos: ResolvedQos::Nice,
            hardware: HardwareInfo {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                total_cpus: 256,
                perflevel0_name: None,
                perflevel0_cpus: None,
                perflevel1_name: None,
                perflevel1_cpus: None,
                numa_nodes: Some(2),
                allowed_cpus_list: None,
                total_mem_mb: Some(1_547_289),
            },
            host_load: None,
            running: vec![r1, r2],
            queued: vec![q1, q2],
            recent: vec![h1, h2, h3],
        }
    }

    fn strip_sgr(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                let _ = chars.by_ref().find(|&ch| ch == 'm');
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn renders_snapshot_with_aligned_headers_and_columns() {
        let snap = sample_snapshot();
        let mut out = String::new();
        render_status(
            &mut out,
            "esx2",
            &snap,
            10_000,
            RenderOpts {
                width: Some(100),
                color: false,
            },
        );
        let expected = "\
esx2  active  CPU 64/64  mem 192G/1511G  2 running, 2 queued
  256 cores (2 NUMA nodes), 1511G RAM, pool 0-63, v0.1.0, up 4h02m

  RUNNING  CPU  MEM    TIME  JOB                       DIR  CORES
  #143      16  48G  28m56s  cohort-saige-bt           ~    16-31
  #161      16  48G   3m29s  cohort-pilot-s2-exact-bt  ~    0-15

  QUEUED  CPU  MEM    WAIT  JOB                 WAITING ON
  #163     16  30G  12m07s  cohort-orient       64/64 CPUs in use
  #164     16  48G  12m07s  cohort-s2-score-qt  #163, after-any #143

  RECENT  RESULT     TIME   ENDED  JOB            REASON
  #172    ok           3s  2m ago  pm75-outliers
  #170    exit 1       3s  4m ago  pm75-compare
  #169    cancelled     -  5m ago  pm75-compare   cancelled by user
";
        assert_eq!(out, expected);

        let mut colored = String::new();
        render_status(
            &mut colored,
            "esx2",
            &snap,
            10_000,
            RenderOpts {
                width: Some(100),
                color: true,
            },
        );
        assert!(colored.contains(GREEN) && colored.contains(DIM) && colored.contains(RED));
        let stripped = colored
            .lines()
            .map(strip_sgr)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        assert_eq!(stripped, expected);
    }

    #[test]
    fn deep_cwd_truncates_from_left_before_crushing_job() {
        let mut snap = sample_snapshot();
        snap.running.truncate(1);
        snap.queued.clear();
        snap.recent.clear();
        snap.running[0].id = 3;
        snap.running[0].effective_cpus = 4;
        snap.running[0].mem_mb = 8 * 1024;
        snap.running[0].assigned_cpus.clear();
        snap.running[0].started_at = Some(9_999);
        snap.running[0].label = "sleep 300 # long-command-name-with-flags --verbose".into();
        snap.running[0].cwd = "/home/alice/.t3/worktrees/rationd/ec44d8bb-d8c1d9fc2e86938b".into();

        let mut out = String::new();
        render_running(
            &mut out,
            &snap,
            10_000,
            RenderOpts {
                width: Some(80),
                color: false,
            },
        );
        let expected = concat!(
            "  RUNNING  CPU  MEM  TIME  JOB                            DIR\n",
            "  #3         4   8G    1s  sleep 300 # long-command-nam…  …d8bb-d8c1d9fc2e86938b\n",
        );
        assert_eq!(out, expected);
    }

    #[test]
    fn cjk_and_controls_fit_display_width_at_50_80_120() {
        let mut snap = sample_snapshot();
        snap.running[0].label =
            "bad \x1b]0;unterminated title \u{202E}important\u{202C} 日本語のとても長いコマンド文字列テスト🚀"
                .into();
        snap.running[1].label = "日本語のコマンドを実行する長いラベル名テスト".into();
        snap.queued[0].label = "待機中の日本語ジョブラベルとても長い名前".into();

        for width in [50, 80, 120] {
            let mut out = String::new();
            render_status(
                &mut out,
                "esx2",
                &snap,
                10_000,
                RenderOpts {
                    width: Some(width),
                    color: false,
                },
            );
            assert!(!out.contains('\x1b'));
            assert!(!out.contains('\u{202E}'));
            if width >= 80 {
                assert!(out.contains("important"), "width={width}:\n{out}");
            }
            for line in out.lines() {
                assert!(
                    display_width(line) <= width,
                    "width {width} exceeded ({}): {line}",
                    display_width(line)
                );
            }
        }
    }

    #[test]
    fn watch_frame_clips_height_wraps_unreachable_and_plain_has_no_escapes() {
        let mut unreach = String::new();
        render_unreachable(
            &mut unreach,
            "deadbox",
            "remote host 'deadbox' (nonexistent.invalid) failed (exit 255): ssh: Could not resolve hostname",
            RenderOpts {
                width: Some(50),
                color: false,
            },
        );
        assert!(unreach.contains("Could not resolve hostname"));
        assert!(unreach.lines().count() >= 3);
        for line in unreach.lines() {
            assert!(display_width(line) <= 50, "overflow: {line}");
        }

        let frame = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\n";
        let clipped = format_watch_frame(frame, 1.0, Some((60, 6)), false);
        assert!(clipped.contains("  … 6 more lines\n"));
        assert_eq!(clipped.matches('\n').count(), 5);

        let tiny = format_watch_frame(frame, 1.0, Some((60, 1)), false);
        assert_eq!(tiny.matches('\n').count(), 0);
        assert!(tiny.contains("refreshing every 1s"));

        let plain = format_watch_frame(frame, 1.0, None, false);
        assert!(!plain.contains('\x1b'));
        assert_eq!(plain, format!("{frame}\n"));
    }

    #[test]
    fn renders_host_and_container_load_compactly_across_widths() {
        // 1. v0.2.0 compatibility (`host_load: None`): header has exactly 2 lines and no load line.
        let mut base = sample_snapshot();
        base.running.clear();
        base.queued.clear();
        base.recent.clear();
        base.host_load = None;
        let mut none_out = String::new();
        render_status(
            &mut none_out,
            "v020",
            &base,
            10_000,
            RenderOpts {
                width: Some(80),
                color: false,
            },
        );
        assert_eq!(none_out.lines().count(), 2, "out:\n{none_out}");
        assert!(!none_out.contains("host load:"));
        assert!(!none_out.contains("container load:"));

        // 2. Host-only 4-core laptop.
        let mut laptop = base.clone();
        laptop.max_cpus = 4;
        laptop.used_cpus = 1;
        laptop.max_mem_mb = Some(16 * 1024);
        laptop.used_mem_mb = 0;
        laptop.cpu_pool = None;
        laptop.hardware.total_cpus = 4;
        laptop.hardware.numa_nodes = None;
        laptop.hardware.total_mem_mb = Some(16 * 1024);
        laptop.host_load = Some(HostLoad {
            cpu_busy: 1.4,
            cpu_total: 4,
            pool_cpu_busy: None,
            pool_cpu_total: None,
            mem_used_mb: Some(6 * 1024),
            mem_total_mb: Some(16 * 1024),
            scope: LoadScope::Host,
        });

        // 3. 256-core 1.5T server with cpu_pool.
        let mut server = base.clone();
        server.host_load = Some(HostLoad {
            cpu_busy: 42.3,
            cpu_total: 256,
            pool_cpu_busy: Some(12.1),
            pool_cpu_total: Some(64),
            mem_used_mb: Some(180 * 1024),
            mem_total_mb: Some(1_547_289),
            scope: LoadScope::Host,
        });

        // 4. Container scope (cgroup quota + memory limit).
        let mut container = laptop.clone();
        container.host_load = Some(HostLoad {
            cpu_busy: 2.1,
            cpu_total: 4,
            pool_cpu_busy: None,
            pool_cpu_total: None,
            mem_used_mb: Some(2 * 1024),
            mem_total_mb: Some(8 * 1024),
            scope: LoadScope::Container,
        });

        let cases = [
            ("laptop", &laptop, "  host load: 1.4/4 CPUs, 6G/16G RAM"),
            (
                "esx2",
                &server,
                "  host load: 42.3/256 CPUs (pool 12.1/64), 180G/1511G RAM",
            ),
            (
                "pod1",
                &container,
                "  container load: 2.1/4 CPUs, 2G/8G RAM",
            ),
        ];

        for (host, snap, expected_load_line) in cases {
            for width in [50, 80, 120] {
                let mut plain = String::new();
                render_status(
                    &mut plain,
                    host,
                    snap,
                    10_000,
                    RenderOpts {
                        width: Some(width),
                        color: false,
                    },
                );
                let lines: Vec<&str> = plain.lines().collect();
                assert_eq!(lines.len(), 3, "host={host} width={width}:\n{plain}");
                for line in &lines {
                    assert!(
                        display_width(line) <= width,
                        "host={host} width={width} exceeded ({}): {line}",
                        display_width(line)
                    );
                }
                if width >= 80 {
                    assert_eq!(
                        lines[1], expected_load_line,
                        "host={host} width={width} truncated load line"
                    );
                }

                let mut colored = String::new();
                render_status(
                    &mut colored,
                    host,
                    snap,
                    10_000,
                    RenderOpts {
                        width: Some(width),
                        color: true,
                    },
                );
                let colored_lines: Vec<&str> = colored.lines().collect();
                assert!(
                    colored_lines[1].starts_with(DIM),
                    "host={host} load line should be DIM: {:?}",
                    colored_lines[1]
                );
                let stripped = colored_lines
                    .iter()
                    .map(|l| strip_sgr(l))
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n";
                assert_eq!(stripped, plain, "host={host} width={width}");
            }
        }

        // 5. Full-host `cpu_pool` omits redundant `(pool X/Y)` when equal to host load.
        let mut full_pool = server.clone();
        full_pool.cpu_pool = Some("0-63".into());
        full_pool.host_load = Some(HostLoad {
            cpu_busy: 12.1,
            cpu_total: 64,
            pool_cpu_busy: Some(12.1),
            pool_cpu_total: Some(64),
            mem_used_mb: Some(64 * 1024),
            mem_total_mb: Some(256 * 1024),
            scope: LoadScope::Host,
        });
        let mut full_out = String::new();
        render_status(
            &mut full_out,
            "full-box",
            &full_pool,
            10_000,
            RenderOpts {
                width: Some(120),
                color: false,
            },
        );
        assert!(
            full_out.contains("  host load: 12.1/64 CPUs, 64G/256G RAM\n"),
            "redundant pool suffix should be omitted:\n{full_out}"
        );
        assert!(
            full_out.contains("pool 0-63,"),
            "expected pool spec on hardware line:\n{full_out}"
        );

        // 6. Banker's-rounding tie consistency: 1.24 and 1.25 both format as "1.2" (omit pool),
        // while 1.25 ("1.2") and 1.26 ("1.3") differ (must keep pool).
        let mut tie_same = full_pool.clone();
        tie_same.host_load = Some(HostLoad {
            cpu_busy: 1.25,
            cpu_total: 4,
            pool_cpu_busy: Some(1.24),
            pool_cpu_total: Some(4),
            mem_used_mb: None,
            mem_total_mb: None,
            scope: LoadScope::Host,
        });

        // 7. `cpu_quota` and `submit_cpu_quota` render on the hardware line when present.
        let mut quota_warn = container.clone();
        quota_warn.cpu_quota = Some("not enforced (outside user systemd slice)".to_string());
        let mut quota_out = String::new();
        render_status(
            &mut quota_out,
            "tiny-pod",
            &quota_warn,
            10_000,
            RenderOpts {
                width: Some(120),
                color: false,
            },
        );
        assert!(
            quota_out.contains("CPU limits not enforced (outside user systemd slice)"),
            "expected cpu_quota enforcement status on hardware line:\n{quota_out}"
        );

        let mut split_quota = laptop.clone();
        split_quota.cpu_quota = Some("enforced".to_string());
        split_quota.submit_cpu_quota =
            Some("not enforced (enclosing cgroup sets limits)".to_string());
        let mut split_out = String::new();
        render_status(
            &mut split_out,
            "devbox",
            &split_quota,
            10_000,
            RenderOpts {
                width: Some(160),
                color: false,
            },
        );
        assert!(
            split_out.contains(
                "CPU limits enforced; submitted jobs not enforced (enclosing cgroup sets limits)"
            ),
            "expected split foreground/submitted quota status on hardware line:\n{split_out}"
        );
        let mut tie_same_out = String::new();
        render_status(
            &mut tie_same_out,
            "tie-same",
            &tie_same,
            10_000,
            RenderOpts {
                width: Some(120),
                color: false,
            },
        );
        assert!(
            tie_same_out.contains("  host load: 1.2/4 CPUs\n"),
            "identical formatted tenths must omit redundant pool:\n{tie_same_out}"
        );

        let mut tie_diff = tie_same;
        tie_diff.host_load.as_mut().unwrap().pool_cpu_busy = Some(1.26);
        let mut tie_diff_out = String::new();
        render_status(
            &mut tie_diff_out,
            "tie-diff",
            &tie_diff,
            10_000,
            RenderOpts {
                width: Some(120),
                color: false,
            },
        );
        assert!(
            tie_diff_out.contains("  host load: 1.2/4 CPUs (pool 1.3/4)\n"),
            "distinct formatted tenths must show pool:\n{tie_diff_out}"
        );
    }
}
