//! Rendering.
//!
//! Bars and graphs are written straight into the frame buffer, cell by cell,
//! as igtop does: a label, bar and figure share one row, and each cell of a
//! bar gets its own colour from the ramp — a stock gauge paints one flat colour.

use crate::app::{parts_from_ends, App, Damped, Disk, Net};
use crate::config::{self, Boxes, NetScale, ZfsIo};
use crate::procs::{self, Proc, Row, SortKey};
use crate::sys::ArcStats;
use crate::theme::*;
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

/// A window drawn over everything else.
pub enum Popup<'a> {
    Signal(&'a Proc),
    Renice(&'a Proc, i32),
    /// The help window, scrolled down this many lines.
    Help { vim: bool, scroll: usize },
    /// The disks menu: (name, filesystem, shown), in order, and the cursor.
    Disks { items: Vec<(String, String, bool)>, cursor: usize },
}

pub struct View<'a> {
    pub app: &'a App,
    pub smooth: bool,
    pub icons: bool,
    pub interval_ms: u64,
    pub paused: bool,
    /// Filtered and sorted (or arranged as a tree).
    pub rows: &'a [Row<'a>],
    pub selected: usize,
    pub offset: usize,
    pub sort: SortKey,
    pub desc: bool,
    pub tree: bool,
    pub guests: bool,
    pub guest_metrics_right: bool,
    pub per_core: bool,
    pub filter: &'a str,
    pub editing: bool,
    pub net: Option<usize>,
    /// The chosen network graph scale in Mbit/s, before the link-speed cap.
    pub net_scale: NetScale,
    /// Which read/write figures the ZFS pool rows show.
    pub zfs_io: ZfsIo,
    pub popup: Option<Popup<'a>>,
    pub status: Option<(&'a str, bool)>,
    pub kernel_threads: bool,
    pub list_paused: bool,
    pub boxes: Boxes,
    pub clock: Option<String>,
    /// The disks box's rows: shown ones only, in the configured order.
    pub disks: Vec<&'a Disk>,
}

/// Where things landed on screen, for the mouse and for paging.
#[derive(Clone, Copy, Debug, Default)]
pub struct Hit {
    /// The process table's data rows: first row's area, one line per row.
    pub rows: Rect,
}

// ─────────────────────────── formatting ───────────────────────────

/// Compact byte formatting: the value column is narrow and `5.94 GiB` reads no
/// better than `5.94G` at a glance.
pub fn short_bytes(b: u64) -> String {
    const U: [(u64, &str); 5] = [(1 << 40, "T"), (1 << 30, "G"), (1 << 20, "M"), (1 << 10, "K"), (1, "B")];
    for (div, suf) in U {
        if b >= div {
            let v = b as f64 / div as f64;
            return if v >= 100.0 || div == 1 {
                format!("{:.0}{}", v, suf)
            } else if v >= 10.0 {
                format!("{:.1}{}", v, suf)
            } else {
                format!("{:.2}{}", v, suf)
            };
        }
    }
    "0B".into()
}

pub fn rate(bps: f64) -> String {
    format!("{}/s", short_bytes(bps.max(0.0) as u64))
}

pub fn duration(s: f64) -> String {
    let s = s.max(0.0) as u64;
    let (d, h, m) = (s / 86_400, s / 3600 % 24, s / 60 % 60);
    if d > 0 {
        format!("{}d {}h", d, h)
    } else if h > 0 {
        format!("{}h {:02}m", h, m)
    } else {
        format!("{}m {:02}s", m, s % 60)
    }
}

/// CPU time as top's TIME+ column reads it, compacted past a day.
pub fn cpu_time(s: f64) -> String {
    let cs = (s.max(0.0) * 100.0) as u64;
    let secs = cs / 100;
    if secs >= 86_400 {
        format!("{}d{:02}h", secs / 86_400, secs / 3600 % 24)
    } else if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, secs / 60 % 60)
    } else {
        format!("{}:{:02}.{:02}", secs / 60, secs % 60, cs % 100)
    }
}

fn si(v: f64) -> String {
    if v >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 1e4 {
        format!("{:.0}k", v / 1e3)
    } else if v >= 1e3 {
        format!("{:.1}k", v / 1e3)
    } else {
        format!("{:.0}", v)
    }
}

/// Keeps the end of a path, which is the part that tells mounts apart.
fn tail(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n <= w {
        s.to_string()
    } else {
        let keep: String = s.chars().skip(n + 1 - w).collect();
        format!("…{}", keep)
    }
}

/// `s` cut to `w` characters, the end replaced by `…` if it does not fit.
fn cut(s: &str, w: usize) -> String {
    if s.chars().count() <= w {
        s.to_string()
    } else if w == 0 {
        String::new()
    } else {
        format!("{}…", s.chars().take(w - 1).collect::<String>())
    }
}

// ─────────────────────────── primitives ───────────────────────────

/// Writes `s` at (x, y), clipped to `w` cells. Returns the x after it.
fn put(buf: &mut Buffer, x: u16, y: u16, w: usize, s: &str, style: Style) -> u16 {
    if w == 0 {
        return x;
    }
    buf.set_stringn(x, y, s, w, style).0
}

/// Spans laid end to end, right-aligned so the last ends at `right`.
fn put_right(buf: &mut Buffer, right: u16, y: u16, parts: &[(String, Color)]) {
    let total: usize = parts.iter().map(|(s, _)| s.chars().count()).sum();
    let mut x = right.saturating_sub(total as u16);
    for (s, c) in parts {
        x = put(buf, x, y, right.saturating_sub(x) as usize, s, Style::default().fg(*c));
    }
}

/// The ramp colour of every cell along a bar `width` cells long.
fn ramp_cells(width: usize) -> Vec<Color> {
    let span = (width.saturating_sub(1)).max(1) as f64;
    (0..width).map(|i| ramp(i as f64 / span)).collect()
}

/// A gradient bar `colours.len()` cells long, the tip an eighth-block for
/// sub-cell resolution, the rest a dotted track.
fn bar(buf: &mut Buffer, x: u16, y: u16, pct: f64, colours: &[Color], room: usize) {
    bar_shaded(buf, x, y, pct, colours, room, None);
}

/// As `bar`, but the filled cells from `shade` % onwards are drawn as `▒`:
/// a part of the whole set apart without leaving the ramp, such as the ARC's
/// share of USED.
fn bar_shaded(buf: &mut Buffer, x: u16, y: u16, pct: f64, colours: &[Color], room: usize, shade: Option<f64>) {
    let bw = colours.len();
    let filled = (pct / 100.0 * bw as f64 * 8.0).round().max(0.0) as usize;
    let full = (filled / 8).min(bw);
    let rem = filled % 8;
    let shade_from = shade.map(|s| (s / 100.0 * bw as f64).round().max(0.0) as usize);
    for (i, &colour) in colours.iter().enumerate().take(room) {
        let (sym, fg) = if i < full {
            (if shade_from.is_some_and(|s| i >= s) { "▒" } else { "█" }, colour)
        } else if i == full && rem > 0 {
            (EIGHTHS[rem - 1], colour)
        } else {
            (TRACK_CH, TRACK)
        };
        if let Some(c) = buf.cell_mut((x + i as u16, y)) {
            c.set_symbol(sym).set_fg(fg);
        }
    }
}

/// Parts laid end to end along one bar, each in its own colour, measured
/// against `total`, with an optional tick at `marker` on the empty track.
struct Stack {
    /// (amount, colour, glyph).
    parts: Vec<(f64, Color, &'static str)>,
    total: f64,
    marker: Option<f64>,
    /// Give every part above zero at least one cell. Off where a part is
    /// nearly always a sliver (ZFS dirty data in USED) and a permanent cell
    /// would overstate it.
    keep_thin: bool,
}

/// Draws a `Stack` `width` cells long. Each part's end is rounded from the
/// running sum, so the parts add up to the whole; with `keep_thin`, a part
/// above zero still gets at least one cell, so a thin class never disappears.
///
/// A grey `│` divides each part from the next. Each divider cell is taken
/// from whichever part has the most cells at that moment, never from a part's
/// last cell, so every part stays visible and the bar keeps its length. A
/// divider no part can pay for is left out: the colours still tell the parts
/// apart, and the bar never reads fuller than its parts.
fn stacked_bar(buf: &mut Buffer, x: u16, y: u16, s: &Stack, width: usize) {
    // Which part each filled cell belongs to.
    let mut owner: Vec<usize> = Vec::new();
    if s.total > 0.0 {
        let mut acc = 0.0;
        for (k, &(v, _, _)) in s.parts.iter().enumerate() {
            if v <= 0.0 {
                continue;
            }
            acc += v;
            let end = (acc / s.total * width as f64).round() as usize;
            let n = end.saturating_sub(owner.len()).max(usize::from(s.keep_thin));
            owner.extend(std::iter::repeat_n(k, n));
        }
    }
    let filled = owner.len();

    // Insert the dividers (None), then pay for each with one cell from the
    // part that has the most cells left, keeping at least one of its own;
    // ties go to the earlier part. A divider nothing can pay for is removed,
    // so the bar is never longer than `filled`.
    let mut seq: Vec<Option<usize>> = Vec::with_capacity(filled + s.parts.len());
    for (i, &k) in owner.iter().enumerate() {
        if i > 0 && owner[i - 1] != k {
            seq.push(None);
        }
        seq.push(Some(k));
    }
    let mut own: Vec<usize> = (0..s.parts.len()).map(|k| owner.iter().filter(|o| **o == k).count()).collect();
    for _ in 0..seq.len() - filled {
        let donor = (0..own.len()).filter(|&k| own[k] > 1).rev().max_by_key(|&k| own[k]);
        if let Some(k) = donor {
            own[k] -= 1;
        }
        // The donor's last cell, or with no donor the last divider.
        if let Some(i) = seq.iter().rposition(|c| *c == donor) {
            seq.remove(i);
        }
    }
    let mut cells: Vec<(&str, Color)> = seq
        .iter()
        .map(|c| match c {
            Some(k) => (s.parts[*k].2, s.parts[*k].1),
            None => ("│", DIVIDER),
        })
        .collect();
    cells.truncate(width);
    let mark = s
        .marker
        .filter(|_| s.total > 0.0 && width > 0)
        .map(|m| ((m / s.total * width as f64) as usize).min(width - 1));
    for i in 0..width {
        let (sym, fg) = match cells.get(i) {
            Some(&c) => c,
            None if mark == Some(i) => ("│", AMBER),
            None => (TRACK_CH, TRACK),
        };
        if let Some(c) = buf.cell_mut((x + i as u16, y)) {
            c.set_symbol(sym).set_fg(fg);
        }
    }
}

/// A bar row: glyph, label, name, bar, right-aligned value.
struct BarRow {
    icon: &'static str,
    icon_colour: Color,
    class: String,
    name: String,
    pct: f64,
    /// Drawn instead of the bar: a one-line history, 0-100, oldest first.
    hist: Option<Vec<f64>>,
    /// Drawn instead of the bar: parts of a whole.
    stack: Option<Stack>,
    /// Filled cells from this % onwards are shaded; see `bar_shaded`.
    shade: Option<f64>,
    value: Vec<(String, Color)>,
}

/// Column widths shared by every row of one block, so bars line up.
struct Cols {
    class: usize,
    name: usize,
    value: usize,
}

impl Cols {
    fn bar_width(&self, area: Rect) -> usize {
        (area.width as usize).saturating_sub(4 + self.class + self.name + self.value + 2).max(6)
    }
}

fn render_bar_rows(buf: &mut Buffer, area: Rect, rows: &[BarRow], cols: &Cols) {
    let bw = cols.bar_width(area);
    let colours = ramp_cells(bw);
    let right = area.right();
    let room = |x: u16| right.saturating_sub(x) as usize;
    for (row, r) in rows.iter().enumerate() {
        let y = area.y + row as u16;
        if y >= area.bottom() {
            break;
        }
        let x = area.x + 2;
        let x = put(buf, x, y, room(x), r.icon, Style::default().fg(r.icon_colour)) + 1;
        let x = put(
            buf,
            x,
            y,
            room(x),
            &format!("{:<w$}", r.class, w = cols.class),
            Style::default().fg(LABEL).add_modifier(Modifier::BOLD),
        );
        let x = put(buf, x, y, room(x), &format!("{:<w$}", r.name, w = cols.name), Style::default().fg(DIM));
        let x = x + 1;
        match &r.hist {
            Some(h) => {
                // The empty track first, so the history reads as a bar's twin.
                bar(buf, x, y, 0.0, &colours, room(x));
                let width = bw.min(room(x)) as u16;
                let data: Vec<f64> = h.iter().map(|v| v / 100.0).collect();
                graph(buf, Rect { x, y, width, height: 1 }, &data, true);
            }
            None => match &r.stack {
                Some(s) => stacked_bar(buf, x, y, s, bw.min(room(x))),
                None => bar_shaded(buf, x, y, r.pct, &colours, room(x), r.shade),
            },
        }
        put_right(buf, right.saturating_sub(1), y, &r.value);
    }
}

/// A filled area graph, newest column at the right edge, growing leftwards
/// until full. Each column is coloured by its own height from the bar ramp,
/// so a spike is the colour a bar would be at that level.
///
/// `up` grows from the bottom; otherwise from the top, for the mirrored half
/// of the network graph. A partial cell hanging from the top is drawn as the
/// complementary lower block in reverse video: the glyph takes the terminal's
/// background and the rest of the cell the colour.
fn graph(buf: &mut Buffer, area: Rect, data: &[f64], up: bool) {
    let h = area.height as usize;
    if h == 0 || area.width == 0 {
        return;
    }
    let n = data.len().min(area.width as usize);
    let data = &data[data.len() - n..];
    let x0 = area.right() - n as u16;
    for (i, &v) in data.iter().enumerate() {
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        let mut total = (v * h as f64 * 8.0).round() as usize;
        // Anything at all shows as a hairline: an idle link and a quiet one
        // should not look the same.
        if v > 0.0 {
            total = total.max(1);
        }
        let colour = ramp(v);
        let x = x0 + i as u16;
        for r in 0..h {
            let fill = total.saturating_sub(r * 8).min(8);
            if fill == 0 {
                break;
            }
            let y = if up { area.bottom() - 1 - r as u16 } else { area.y + r as u16 };
            let Some(c) = buf.cell_mut((x, y)) else { continue };
            if fill == 8 {
                c.set_symbol("█").set_fg(colour);
            } else if up {
                c.set_symbol(VEIGHTHS[fill - 1]).set_fg(colour);
            } else {
                c.set_symbol(VEIGHTHS[7 - fill])
                    .set_style(Style::default().fg(colour).bg(Color::Reset).add_modifier(Modifier::REVERSED));
            }
        }
    }
}

fn boxed<'a>(title: Vec<Span<'a>>) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(CHROME))
        .title(Line::from(title))
}

fn rule<'a>(title: Vec<Span<'a>>) -> Block<'a> {
    Block::default().borders(Borders::TOP).border_style(Style::default().fg(TRACK)).title(Line::from(title))
}

fn divider(buf: &mut Buffer, area: Rect) {
    let w = (area.width as usize).saturating_sub(4);
    put(buf, area.x + 2, area.y, w, &"╌".repeat(w), Style::default().fg(TRACK));
}

fn dim(s: impl Into<String>) -> (String, Color) {
    (s.into(), DIM)
}

fn title_span<'a>(icon: &'a str, name: &'a str) -> [Span<'a>; 2] {
    [
        Span::styled(format!(" {} ", icon), Style::default().fg(TITLE)),
        Span::styled(name, Style::default().fg(TITLE).add_modifier(Modifier::BOLD)),
    ]
}

// ───────────────────────────── frame ─────────────────────────────

pub fn draw(f: &mut Frame, v: &View) -> Hit {
    let area = f.area();
    let hit = if joined_layout(v, area.width) { draw_joined(f, area, v) } else { draw_stacked(f, area, v) };
    match &v.popup {
        Some(Popup::Signal(p)) => draw_signal(f, area, p),
        Some(Popup::Renice(p, n)) => draw_renice(f, area, p, *n),
        Some(Popup::Help { vim, scroll }) => draw_help(f, area, *vim, *scroll),
        Some(Popup::Disks { items, cursor }) => draw_disk_menu(f, area, items, *cursor),
        None => {}
    }
    hit
}

/// The joined layout needs the CPU, memory and network boxes all shown, and a
/// terminal wide enough for the bars and the core grid side by side.
fn joined_layout(v: &View, width: u16) -> bool {
    let b = v.boxes;
    b.cpu && b.mem && b.net && cpu_split(width)
}

/// The joined layout. The memory box (with the ARC detail) sits directly
/// under the CPU bars, and the CPU history beside it under the core grid, in
/// the CPU box's own frame:
///
/// ```text
/// ╭─ cpu ──────────────────────────────────╮
/// │ bars                 cores             │
/// ├─ memory ───────────┬╮ history          │
/// │ memory + zfs arc   ││                  │
/// ╰────────────────────╯╰──────────────────╯
/// ╭─ disks ────────────╮╭─ network ────────╮
/// ```
///
/// The CPU frame's lower edge on the left is the memory box's top border.
fn draw_joined(f: &mut Frame, area: Rect, v: &View) -> Hit {
    let b = v.boxes;
    let a = v.app;
    let ic = icons(v.icons);

    // Top border, the summary and its gap, then the bars and core grid.
    let cpu_h = 1 + 2 + cpu_body_lines(v, area.width) as u16;
    let mem_h = 2 + mem_inner_lines(v, true);
    // The network box under the history keeps room for a graph row per
    // direction; the disks box beside it takes the same height.
    let disks = v.disks.len().min(6) as u16;
    let lower_h = (2 + disks.max(1)).max(8);
    let mut cons = vec![Constraint::Length(1), Constraint::Length(cpu_h)];
    cons.push(if b.proc { Constraint::Length(mem_h + lower_h) } else { Constraint::Min(0) });
    if b.proc {
        cons.push(Constraint::Min(6));
    }
    let parts = Layout::vertical(cons).split(area);
    draw_header(f, parts[0], v);
    let (top, mid) = (parts[1], parts[2]);
    let cols = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).split(mid);
    let (left, right) = (cols[0], cols[1]);
    let mem_h = mem_h.min(mid.height);

    // CPU: an open-bottomed frame round the bars and cores.
    let mut title = title_span(ic.cpu, &a.cpu_model).to_vec();
    title.push(Span::styled(format!(" · {} threads ", a.threads), Style::default().fg(DIM)));
    let block = boxed(title).borders(Borders::TOP | Borders::LEFT | Borders::RIGHT);
    let inner = block.inner(top);
    f.render_widget(block, top);
    draw_cpu_inner(f, inner, top.width, v);

    // The CPU frame's right-hand leg, holding the history.
    let leg = Rect { y: mid.y, height: mem_h, ..right };
    let leg_block = Block::default()
        .borders(Borders::LEFT | Borders::RIGHT | Borders::BOTTOM)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(CHROME));
    let leg_inner = leg_block.inner(leg);
    f.render_widget(leg_block, leg);
    if leg_inner.height > 1 {
        draw_cpu_history(f, leg_inner, v);
    }

    draw_mem(f, Rect { y: mid.y, height: mem_h, ..left }, v, true);

    // Where the frames meet: the CPU's left border runs into the memory
    // box's top border, which runs on into the history leg.
    let buf = f.buffer_mut();
    let chrome = Style::default().fg(CHROME);
    for (x, sym) in [(left.x, "├"), (left.right() - 1, "┬"), (right.x, "╮")] {
        if let Some(c) = buf.cell_mut((x, mid.y)) {
            c.set_symbol(sym).set_style(chrome);
        }
    }

    let lower = Rect { y: mid.y + mem_h, height: mid.height - mem_h, ..mid };
    if lower.height >= 3 {
        draw_disks(f, Rect { y: lower.y, height: lower.height, ..left }, v);
        draw_net(f, Rect { y: lower.y, height: lower.height, ..right }, v);
    }
    if b.proc {
        draw_procs(f, parts[3], v)
    } else {
        Hit::default()
    }
}

/// The original layout: CPU box, then memory and disks beside the network,
/// then processes, each box shown or hidden on its own.
fn draw_stacked(f: &mut Frame, area: Rect, v: &View) -> Hit {
    let b = v.boxes;

    let mem_rows = mem_rows(v, false).len() as u16;
    let disks = v.disks.len().min(6) as u16;
    let mid_h = ((3 + mem_rows) + (2 + disks.max(1))).max(12);
    let mid = b.mem || b.net;

    // The last box shown takes whatever height is left.
    let mut cons = vec![Constraint::Length(1)];
    let last_is = |which: u8| match which {
        0 => !mid && !b.proc,
        1 => !b.proc,
        _ => true,
    };
    if b.cpu {
        cons.push(if last_is(0) { Constraint::Min(0) } else { Constraint::Length(cpu_height(v, area.width)) });
    }
    if mid {
        cons.push(if last_is(1) { Constraint::Min(0) } else { Constraint::Length(mid_h) });
    }
    if b.proc {
        cons.push(Constraint::Min(6));
    }
    let parts = Layout::vertical(cons).split(area);
    draw_header(f, parts[0], v);

    let mut i = 1;
    if b.cpu {
        draw_cpu(f, parts[i], v);
        i += 1;
    }
    if mid {
        let cols: Vec<Rect> = match (b.mem, b.net) {
            (true, true) => Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                .split(parts[i])
                .to_vec(),
            _ => vec![parts[i]],
        };
        if b.mem {
            let left = Layout::vertical([Constraint::Length(3 + mem_rows), Constraint::Min(3)]).split(cols[0]);
            draw_mem(f, left[0], v, false);
            draw_disks(f, left[1], v);
        }
        if b.net {
            draw_net(f, *cols.last().unwrap(), v);
        }
        i += 1;
    }
    if b.proc {
        draw_procs(f, parts[i], v)
    } else {
        Hit::default()
    }
}

fn draw_header(f: &mut Frame, area: Rect, v: &View) {
    let a = v.app;
    let ic = icons(v.icons);
    let mut spans = vec![
        Span::styled(format!(" {}", a.host), Style::default().fg(TITLE).add_modifier(Modifier::BOLD)),
        Span::styled("  istop", Style::default().fg(DIM)),
    ];
    if let Some(c) = &a.own_container {
        spans.push(Span::styled(format!(" ({})", c), Style::default().fg(BLUE)));
    }
    if let Some(t) = &v.clock {
        spans.push(Span::styled(format!("  {} ", ic.clock), Style::default().fg(DIM)));
        spans.push(Span::styled(t.clone(), Style::default().fg(TEXT)));
    }
    spans.push(Span::styled(format!("  {} ", ic.uptime), Style::default().fg(DIM)));
    spans.push(Span::styled(format!("up {}", duration(a.uptime_s)), Style::default().fg(TEXT)));
    spans.push(Span::styled(format!("  {} ms", v.interval_ms), Style::default().fg(DIM)));
    if let Some(bat) = &a.battery {
        let charging = bat.status == "Charging" || bat.status == "Full";
        spans.push(Span::styled(
            format!("  {} ", if charging { ic.plug } else { ic.battery }),
            Style::default().fg(if charging { MINT } else { AMBER }),
        ));
        // Coloured as a gauge that is good when full: the ramp, reversed.
        spans.push(Span::styled(format!("{:.0}%", bat.pct), Style::default().fg(value_colour(100.0 - bat.pct))));
        if let Some(w) = bat.watts {
            spans.push(Span::styled(format!(" {:.1} W", w), Style::default().fg(DIM)));
        }
        if let Some(s) = bat.secs.filter(|s| *s > 60.0 && *s < 30.0 * 86_400.0) {
            spans.push(Span::styled(format!(" {}", duration(s)), Style::default().fg(DIM)));
        }
    }
    if !v.smooth {
        spans.push(Span::styled("  raw", Style::default().fg(AMBER)));
    }
    if v.paused {
        spans.push(Span::styled("  paused", Style::default().fg(WARN).add_modifier(Modifier::BOLD)));
    }
    if let Some((msg, err)) = v.status {
        spans.push(Span::styled(
            format!("  {}", msg),
            Style::default().fg(if err { WARN } else { MINT }).add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled("   q quit  ? help", Style::default().fg(CHROME)));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ────────────────────────────── CPU ──────────────────────────────

const CORE_CELL_MIN: usize = 18;
const HISTORY_H: u16 = 5;

fn cpu_rows(v: &View) -> (Vec<BarRow>, usize) {
    let a = v.app;
    let ic = icons(v.icons);
    let [total, user, system, iowait, steal] = a.cpu_bars.map(|d| d.get(v.smooth));
    let s = &a.share;
    let pct_row = |icon, colour, class: &str, shown: f64, raw: f64| BarRow {
        icon,
        icon_colour: colour,
        class: class.into(),
        name: String::new(),
        pct: shown,
        hist: None,
        stack: None,
        shade: None,
        value: vec![(format!("{:.1} %", raw), value_colour(raw))],
    };
    let mut rows = vec![
        pct_row(ic.cpu, TITLE, "CPU", total, s.busy),
        pct_row(ic.user, MINT, "USER", user, s.user),
        pct_row(ic.system, VIOLET, "SYSTEM", system, s.system),
        pct_row(ic.iowait, AMBER, "IOWAIT", iowait, s.iowait),
        pct_row(ic.steal, BLUE, "STEAL", steal, s.steal),
    ];
    let breakdown = rows.len();
    if let Some(t) = a.temp_c {
        rows.push(BarRow {
            icon: ic.temp,
            icon_colour: MINT,
            class: "TEMP".into(),
            name: String::new(),
            pct: a.temp_bar.get(v.smooth),
            hist: None,
            stack: None,
            shade: None,
            value: vec![(format!("{:.0} / {:.0} °C", t, a.temp_crit_c), TEXT)],
        });
    }
    if let (Some(w), Some(l)) = (a.cpu_watts, a.cpu_limit_w) {
        rows.push(BarRow {
            icon: ic.power,
            icon_colour: AMBER,
            class: "POWER".into(),
            name: String::new(),
            pct: a.watts_bar.get(v.smooth),
            hist: None,
            stack: None,
            shade: None,
            value: vec![(format!("{:.1} / {:.0} W", w, l), TEXT)],
        });
    }
    if let (Some(fq), Some(max)) = (a.freq_mhz, a.freq_max_mhz) {
        rows.push(BarRow {
            icon: ic.clock,
            icon_colour: TITLE,
            class: "CLOCK".into(),
            name: String::new(),
            pct: a.freq_bar.get(v.smooth),
            hist: None,
            stack: None,
            shade: None,
            value: vec![(format!("{:.0} / {:.0} MHz", fq, max), TEXT)],
        });
    }
    (rows, breakdown)
}

/// Rows the bar column needs: the breakdown, and the capacity gauges under a
/// divider when there are any.
fn cpu_bar_lines(v: &View) -> usize {
    let (rows, breakdown) = cpu_rows(v);
    if rows.len() > breakdown {
        rows.len() + 1
    } else {
        rows.len()
    }
}

/// Columns and rows of the per-core grid in a pane `width` wide, aiming to be
/// no taller than the bar column beside it.
fn core_grid(n: usize, width: usize, target_rows: usize) -> (usize, usize) {
    if n == 0 {
        return (1, 0);
    }
    let max_cols = (width / CORE_CELL_MIN).max(1);
    let cols = n.div_ceil(target_rows.max(1)).clamp(1, max_cols);
    (cols, n.div_ceil(cols))
}

/// The bars sit beside the core grid on a wide pane, above it on a narrow one.
fn cpu_split(width: u16) -> bool {
    width >= 110
}

fn cpu_body_lines(v: &View, width: u16) -> usize {
    let inner_w = width.saturating_sub(2) as usize;
    let lines = cpu_bar_lines(v);
    let n = v.app.cores.len();
    if cpu_split(width) {
        let (_, rows) = core_grid(n, inner_w * 45 / 100, lines);
        lines.max(rows)
    } else {
        let (_, rows) = core_grid(n, inner_w, 4);
        lines + 1 + rows
    }
}

fn cpu_height(v: &View, width: u16) -> u16 {
    2 + 2 + cpu_body_lines(v, width) as u16 + 1 + HISTORY_H
}

fn draw_cpu(f: &mut Frame, area: Rect, v: &View) {
    let a = v.app;
    let ic = icons(v.icons);
    let mut title = title_span(ic.cpu, &a.cpu_model).to_vec();
    title.push(Span::styled(format!(" · {} threads ", a.threads), Style::default().fg(DIM)));
    let block = boxed(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    draw_cpu_inner(f, inner, area.width, v);
}

/// Everything inside the CPU frame: summary, bars beside (or above) the core
/// grid, and the history in whatever height is left. `width` is the frame's
/// outer width, which decides the split as `cpu_body_lines` does.
fn draw_cpu_inner(f: &mut Frame, inner: Rect, width: u16, v: &View) {
    let a = v.app;
    if inner.height < 4 || inner.width < 30 {
        return;
    }

    let body = cpu_body_lines(v, width) as u16;
    let parts = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(body),
        // The history takes whatever is left, so a CPU box shown alone
        // becomes mostly graph.
        Constraint::Min(0),
    ])
    .split(inner);
    draw_cpu_summary(f, parts[0], v);

    let lines = cpu_bar_lines(v);
    let (bars_area, cores_area) = if cpu_split(width) {
        let s = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).split(parts[1]);
        (s[0], s[1])
    } else {
        let s = Layout::vertical([Constraint::Length(lines as u16 + 1), Constraint::Min(0)]).split(parts[1]);
        (s[0], s[1])
    };

    let (rows, breakdown) = cpu_rows(v);
    let cols = Cols { class: 8, name: 0, value: 17 };
    let buf = f.buffer_mut();
    render_bar_rows(buf, Rect { height: breakdown as u16, ..bars_area }, &rows[..breakdown], &cols);
    if rows.len() > breakdown && bars_area.height as usize > breakdown + 1 {
        divider(buf, Rect { y: bars_area.y + breakdown as u16, height: 1, ..bars_area });
        let rest = Rect {
            y: bars_area.y + breakdown as u16 + 1,
            height: bars_area.height.saturating_sub(breakdown as u16 + 1),
            ..bars_area
        };
        render_bar_rows(buf, rest, &rows[breakdown..], &cols);
    }
    draw_cores(buf, cores_area, &a.cores, v.smooth, lines);

    if parts[2].height > 1 {
        draw_cpu_history(f, parts[2], v);
    }
}

fn draw_cpu_summary(f: &mut Frame, area: Rect, v: &View) {
    let a = v.app;
    let ic = icons(v.icons);
    let figure = |label: &str, value: String, colour: Color| {
        [Span::styled(label.to_string(), Style::default().fg(DIM)), Span::styled(value, Style::default().fg(colour))]
    };
    // Load is judged per thread: 8.0 is idle on 64 threads and saturated on 8.
    let per = |l: f64| value_colour(l / a.threads as f64 * 100.0);
    let mut spans = vec![Span::raw("  "), Span::styled(format!("{} ", ic.load), Style::default().fg(DIM))];
    spans.extend(figure("load ", format!("{:.2}", a.load[0]), per(a.load[0])));
    spans.push(Span::styled(format!(" {:.2}", a.load[1]), Style::default().fg(per(a.load[1]))));
    spans.push(Span::styled(format!(" {:.2}", a.load[2]), Style::default().fg(per(a.load[2]))));
    spans.extend(figure("   run ", a.running.to_string(), TEXT));
    spans.extend(figure("   blocked ", a.blocked.to_string(), if a.blocked > 0 { AMBER } else { TEXT }));
    spans.extend(figure("   procs ", a.procs.list.len().to_string(), TEXT));
    spans.extend(figure("   threads ", a.kthreads.to_string(), TEXT));
    spans.extend(figure("   ctx ", format!("{}/s", si(a.ctxt_per_s)), TEXT));
    spans.extend(figure("   irq ", format!("{}/s", si(a.intr_per_s)), TEXT));
    // Figures that have no ceiling to draw a bar against.
    if a.freq_max_mhz.is_none() {
        if let Some(fq) = a.freq_mhz {
            spans.extend(figure("   clock ", format!("{:.0} MHz", fq), TEXT));
        }
    }
    if a.cpu_limit_w.is_none() {
        if let Some(w) = a.cpu_watts {
            spans.extend(figure("   power ", format!("{:.1} W", w), TEXT));
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_cores(buf: &mut Buffer, area: Rect, cores: &[Damped], smooth: bool, target_rows: usize) {
    let n = cores.len();
    if n == 0 || area.width < 12 || area.height == 0 {
        return;
    }
    let width = area.width.saturating_sub(2) as usize;
    let (cols, rows) = core_grid(n, width, target_rows);
    let cell_w = width / cols;
    let label_w = (n - 1).to_string().len();
    // Label, space, bar, space, "100%", gap.
    let bw = cell_w.saturating_sub(label_w + 1 + 1 + 4 + 2).max(3);
    let colours = ramp_cells(bw);
    for (i, d) in cores.iter().enumerate() {
        // Down the columns first, so CPU numbers run down the page as lscpu
        // lists them.
        let (col, row) = (i / rows, i % rows);
        if row >= area.height as usize {
            continue;
        }
        let x = area.x + 2 + (col * cell_w) as u16;
        let y = area.y + row as u16;
        let x = put(buf, x, y, label_w, &format!("{:>w$}", i, w = label_w), Style::default().fg(DIM)) + 1;
        bar(buf, x, y, d.get(smooth), &colours, bw);
        let raw = d.raw;
        put(buf, x + bw as u16 + 1, y, 4, &format!("{:>3.0}%", raw), Style::default().fg(value_colour(raw)));
    }
}

fn draw_cpu_history(f: &mut Frame, area: Rect, v: &View) {
    let a = v.app;
    let ic = icons(v.icons);
    let w = area.width.saturating_sub(2) as usize;
    let data: Vec<f64> = a.cpu_hist.last(w).collect();
    let peak = data.iter().copied().fold(0.0, f64::max);
    let secs = data.len();
    let span = if secs >= 60 { format!("{}m{:02}s", secs / 60, secs % 60) } else { format!("{}s", secs) };
    let block = rule(vec![
        Span::styled(format!(" {} ", ic.history), Style::default().fg(DIM)),
        Span::styled("cpu", Style::default().fg(LABEL)),
        Span::styled(format!("  peak {:.0}%  · last {}  ", peak, span), Style::default().fg(DIM)),
    ]);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let norm: Vec<f64> = data.iter().map(|v| v / 100.0).collect();
    graph(f.buffer_mut(), Rect { width: inner.width.saturating_sub(1), ..inner }, &norm, true);
}

// ─────────────────────────── memory ───────────────────────────

/// The memory bars. In the joined layout the ZFS ARC row moves down into the
/// ARC section of the box (`draw_arc_section`), beside its legend.
fn mem_rows(v: &View, joined: bool) -> Vec<BarRow> {
    let a = v.app;
    let m = &a.mem;
    let ic = icons(v.icons);
    let pair = |used: u64, total: u64| vec![(format!("{} / {}", short_bytes(used), short_bytes(total)), TEXT)];
    // USED is drawn in parts, used | cache | arc: everything else, the page
    // cache, then (on a ZFS host) the clean ARC and the ARC's dirty data.
    // A host that looks full shows at once how much the caches will give back,
    // and a big write shows its backlog. The parts split memory in use (total
    // minus free) without overlap, so the bar ends where free memory starts,
    // at the figure on the right; see `Mem::in_use_split`. The cache's own
    // figure is in the line above.
    // The parts are smoothed by their ends; see `App::used_ends`.
    let colours = [USED_REST, TITLE, USED_ARC, DIRTY];
    let stack = (m.total > 0).then(|| Stack {
        parts: parts_from_ends(&a.used_ends, v.smooth).into_iter().zip(colours).map(|(p, c)| (p, c, "█")).collect(),
        total: 100.0,
        marker: None,
        keep_thin: false,
    });
    let mut rows = vec![BarRow {
        icon: ic.memory,
        icon_colour: BLUE,
        class: "USED".into(),
        name: String::new(),
        pct: 0.0,
        hist: None,
        stack,
        shade: None,
        value: pair(m.in_use(), m.total),
    }];
    if let Some(arc) = m.arc {
        if !joined {
            rows.push(arc_row(v, &arc));
        }
    }
    if m.swap_total > 0 {
        rows.push(BarRow {
            icon: ic.swap,
            icon_colour: AMBER,
            class: "SWAP".into(),
            name: String::new(),
            pct: a.swap_bar.get(v.smooth),
            hist: None,
            stack: None,
            shade: None,
            value: pair(m.swap_used(), m.swap_total),
        });
    }
    rows
}

/// The parts of the ZFS ARC bar with their legend names and colours, in the
/// order of `ArcStats::parts`.
fn arc_parts(arc: &ArcStats) -> [(&'static str, Color, u64); 5] {
    let [mfu, mru, meta, dnode, other] = arc.parts();
    [("mfu", MINT, mfu), ("mru", BLUE, mru), ("meta", AMBER, meta), ("dnode", VIOLET, dnode), ("other", WARN, other)]
}

/// The ZFS ARC row: its parts stacked against `c_max`, with the target size
/// `c` as a tick on the track.
fn arc_row(v: &View, arc: &ArcStats) -> BarRow {
    let ic = icons(v.icons);
    BarRow {
        icon: ic.arc,
        icon_colour: VIOLET,
        class: "ZFS ARC".into(),
        name: String::new(),
        pct: 0.0,
        hist: None,
        stack: Some(Stack {
            // Smoothed by the parts' ends; see `App::used_ends`.
            parts: parts_from_ends(&v.app.arc_ends, v.smooth)
                .into_iter()
                .zip(arc_parts(arc))
                .map(|(p, (_, c, _))| (p, c, "█"))
                .collect(),
            total: 100.0,
            marker: (arc.max > 0).then(|| arc.target as f64 / arc.max as f64 * 100.0),
            keep_thin: true,
        }),
        shade: None,
        value: vec![(format!("{} / {}", short_bytes(arc.size), short_bytes(arc.max)), TEXT)],
    }
}

/// Rows the memory box needs inside its border.
fn mem_inner_lines(v: &View, joined: bool) -> u16 {
    let arc = if joined && v.app.mem.arc.is_some() { ARC_SECTION } else { 0 };
    1 + mem_rows(v, joined).len() as u16 + arc
}

/// Divider, ARC, legend, MISSES.
const ARC_SECTION: u16 = 4;


fn draw_mem(f: &mut Frame, area: Rect, v: &View, joined: bool) {
    let m = &v.app.mem;
    let ic = icons(v.icons);
    let mut title = title_span(ic.memory, "memory").to_vec();
    title.push(Span::styled(format!(" · {} ", short_bytes(m.total)), Style::default().fg(DIM)));
    let block = boxed(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 2 {
        return;
    }
    let figure = |label: &str, b: u64| {
        [Span::styled(label.to_string(), Style::default().fg(DIM)), Span::styled(short_bytes(b), Style::default().fg(TEXT))]
    };
    let mut spans = vec![Span::raw("  ")];
    spans.extend(figure("available ", m.available));
    spans.extend(figure("   free ", m.free));
    spans.push(Span::styled("   cache ", Style::default().fg(DIM)));
    spans.push(Span::styled(short_bytes(m.cache), Style::default().fg(TITLE)));
    spans.extend(figure("   shared ", m.shmem));
    spans.extend(figure("   dirty ", m.dirty));
    if let Some(arc) = m.arc {
        // ZFS keeps its own dirty data in the ARC, not the page cache, so the
        // figure above misses it; it is the last part of USED.
        spans.push(Span::styled("   zfs dirty ", Style::default().fg(DIM)));
        spans.push(Span::styled(short_bytes(arc.dirty), Style::default().fg(DIRTY)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), Rect { height: 1, ..inner });
    let rows = mem_rows(v, joined);
    let rest = Rect { y: inner.y + 1, height: inner.height - 1, ..inner };
    render_bar_rows(f.buffer_mut(), rest, &rows, &MEM_COLS);
    if let (true, Some(arc)) = (joined, m.arc) {
        let top = rest.y + rows.len() as u16;
        if top < inner.bottom() {
            draw_arc_section(f.buffer_mut(), Rect { y: top, height: inner.bottom() - top, ..inner }, v, &arc);
        }
    }
}

const MEM_COLS: Cols = Cols { class: 8, name: 0, value: 17 };

/// The ARC detail under the memory bars: a divider carrying the hit rate and
/// sizing figures, the stacked ARC row, its legend and a one-line history of
/// misses per second.
fn draw_arc_section(buf: &mut Buffer, area: Rect, v: &View, arc: &ArcStats) {
    let a = v.app;
    let ic = icons(v.icons);
    let row = |i: u16| Rect { y: area.y + i, height: 1, ..area };
    let fits = |i: u16| i < area.height;

    // Divider: ╌╌ zfs arc · hit 99.2% · target 195G · min 181G · 1.33× ╌╌╌
    if fits(0) {
        let r = row(0);
        let right = r.right().saturating_sub(2);
        let room = |x: u16| right.saturating_sub(x) as usize;
        let rule = Style::default().fg(TRACK);
        let dim = Style::default().fg(DIM);
        let mut x = put(buf, r.x + 2, r.y, room(r.x + 2), "╌╌ ", rule);
        x = put(buf, x, r.y, room(x), "zfs arc", Style::default().fg(LABEL));
        x = put(buf, x, r.y, room(x), "  hit ", dim);
        // A hit rate is good when high: coloured as the ramp reversed.
        let (hit, colour) = match a.arc_hit {
            Some(h) => (format!("{:.1}%", h), value_colour(100.0 - h)),
            None => ("idle".to_string(), DIM),
        };
        x = put(buf, x, r.y, room(x), &hit, Style::default().fg(colour));
        let mut tail = format!(" · target {} · min {}", short_bytes(arc.target), short_bytes(arc.min));
        if let Some(ratio) = arc.ratio() {
            tail.push_str(&format!(" · compressed {:.2}×", ratio));
        }
        tail.push(' ');
        x = put(buf, x, r.y, room(x), &tail, dim);
        let n = room(x);
        put(buf, x, r.y, n, &"╌".repeat(n), rule);
    }
    if fits(1) {
        render_bar_rows(buf, row(1), &[arc_row(v, arc)], &MEM_COLS);
    }
    // Legend, starting where the bars start: two spaces, glyph, space, label.
    if fits(2) {
        let r = row(2);
        let room = |x: u16| r.right().saturating_sub(x) as usize;
        let mut x = r.x + 2 + 1 + 1 + MEM_COLS.class as u16 + 1;
        let dim = Style::default().fg(DIM);
        for (name, colour, n) in arc_parts(arc) {
            x = put(buf, x, r.y, room(x), "■ ", Style::default().fg(colour));
            x = put(buf, x, r.y, room(x), &format!("{} {}   ", name, short_bytes(n)), dim);
        }
    }
    if fits(3) {
        // Scaled to its own peak, floored so background noise stays flat.
        let w = MEM_COLS.bar_width(area);
        let data: Vec<f64> = a.arc_miss_hist.last(w).collect();
        let peak = data.iter().copied().fold(10.0, f64::max);
        let misses = BarRow {
            icon: ic.iowait,
            icon_colour: WARN,
            class: "MISSES".into(),
            name: String::new(),
            pct: 0.0,
            hist: Some(data.iter().map(|m| m / peak * 100.0).collect()),
            stack: None,
            shade: None,
            value: vec![(format!("{}/s", si(a.arc_miss_per_s)), TEXT)],
        };
        render_bar_rows(buf, row(3), &[misses], &MEM_COLS);
    }
}

fn draw_disks(f: &mut Frame, area: Rect, v: &View) {
    let ic = icons(v.icons);
    let mut title = title_span(ic.disk, "disks").to_vec();
    title.push(Span::styled(" · local filesystems · io busy % ", Style::default().fg(DIM)));
    // Both mode, with a pool on show: pool rows add the ARC's figures in
    // violet after the disks', and every row keeps their columns aligned.
    let both = v.zfs_io == ZfsIo::Both && v.disks.iter().any(|d| d.mount.fstype == "zpool");
    if both {
        title.push(Span::styled("· zfs r/w disk ", Style::default().fg(DIM)));
        title.push(Span::styled("arc ", Style::default().fg(VIOLET)));
    }
    let block = boxed(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let disks = &v.disks;
    if disks.is_empty() {
        let why = if v.app.disks.is_empty() { "   no local filesystems" } else { "   every disk hidden · d to choose" };
        f.render_widget(Paragraph::new(Span::styled(why, Style::default().fg(DIM))), inner);
        return;
    }
    let class_w = disks.iter().map(|d| d.mount.path.chars().count()).max().unwrap_or(4).clamp(4, 16) + 1;
    let fmt_io = |r: Option<f64>| r.map(|b| short_bytes(b as u64)).unwrap_or_else(|| "-".into());
    let rows: Vec<BarRow> = disks
        .iter()
        .map(|d| {
            let io = |b: Option<f64>| if b.unwrap_or(0.0) >= 1.0 { TEXT } else { DIM };
            let arc = |b: Option<f64>| if b.unwrap_or(0.0) >= 1.0 { VIOLET } else { DIM };
            let (rd, wr) = (d.read_bps, d.write_bps);
            // The ARC's figure after the disks' one; blank on a row that is
            // not a pool, so the columns still line up.
            let arc_cell = |b: Option<f64>| -> (String, Color) {
                if d.mount.fstype == "zpool" {
                    (format!(" {:>6}", fmt_io(b)), arc(b))
                } else {
                    (" ".repeat(7), DIM)
                }
            };
            let busy = d.busy_pct.map(|b| (format!("{:>4.0}%", b), value_colour(b))).unwrap_or_else(|| dim("    -"));
            let mut value = vec![dim("r "), (format!("{:>6}", fmt_io(rd)), io(rd))];
            if both {
                value.push(arc_cell(d.logical_read_bps));
            }
            value.push(dim("  w "));
            value.push((format!("{:>6}", fmt_io(wr)), io(wr)));
            if both {
                value.push(arc_cell(d.logical_write_bps));
            }
            value.push(busy);
            value.push((format!("  {:>6} / {:<6}", short_bytes(d.mount.used), short_bytes(d.mount.total)), TEXT));
            BarRow {
                icon: ic.disk,
                icon_colour: BLUE,
                class: tail(&d.mount.path, class_w - 1),
                name: d.mount.fstype.chars().take(6).collect(),
                pct: 0.0,
                hist: Some(d.busy_hist.ring.iter().copied().collect()),
                stack: None,
                shade: None,
                value,
            }
        })
        .collect();
    // Two ARC cells of 7 columns each in both mode.
    let value_w = if both { 41 + 14 } else { 41 };
    render_bar_rows(f.buffer_mut(), inner, &rows, &Cols { class: class_w, name: 7, value: value_w });
}

// ─────────────────────────── network ───────────────────────────

/// Which interface the graph follows when none is chosen: the busiest
/// physical port over the visible window, else the busiest of any.
pub fn default_net(nets: &[Net]) -> Option<usize> {
    let busy = |n: &Net| n.rx_hist.last(120).chain(n.tx_hist.last(120)).sum::<f64>() + n.rx_bps + n.tx_bps;
    let best = |phys: bool| {
        nets.iter()
            .enumerate()
            .filter(|(_, n)| !phys || n.physical)
            .max_by(|a, b| busy(a.1).total_cmp(&busy(b.1)).then(b.1.name.cmp(&a.1.name)))
            .map(|(i, _)| i)
    };
    best(true).or_else(|| best(false))
}

fn draw_net(f: &mut Frame, area: Rect, v: &View) {
    let a = v.app;
    let ic = icons(v.icons);
    let net = v.net.and_then(|i| a.nets.get(i));
    let mut title = title_span(ic.net, "network").to_vec();
    let fixed = net.and_then(|n| v.net_scale.for_link(n.speed_mbit));
    if let Some(n) = net {
        title.push(Span::styled(" · ", Style::default().fg(DIM)));
        title.push(Span::styled(n.name.clone(), Style::default().fg(TEXT).add_modifier(Modifier::BOLD)));
        if let Some(s) = n.speed_mbit {
            let speed = if s >= 1000 { format!("{} Gbit/s", s as f64 / 1000.0) } else { format!("{} Mbit/s", s) };
            title.push(Span::styled(format!(" · {}", speed), Style::default().fg(DIM)));
        }
        // "link" when following the port, so it reads as the default it is.
        let scale = match (v.net_scale, fixed) {
            (NetScale::Link, Some(_)) => "link".into(),
            (_, f) => f.map_or("auto".into(), config::scale_name),
        };
        title.push(Span::styled(format!(" · scale {}", scale), Style::default().fg(DIM)));
        title.push(Span::styled(
            format!("  {}/{}  b n m ", v.net.unwrap_or(0) + 1, a.nets.len()),
            Style::default().fg(CHROME),
        ));
    }
    let block = boxed(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(n) = net else {
        f.render_widget(Paragraph::new(Span::styled("   no interfaces", Style::default().fg(DIM))), inner);
        return;
    };
    if inner.height < 4 || inner.width < 20 {
        return;
    }

    let w = inner.width.saturating_sub(3) as usize;
    let rx: Vec<f64> = n.rx_hist.last(w).collect();
    let tx: Vec<f64> = n.tx_hist.last(w).collect();
    // One scale for both halves, so a download and an upload of the same rate
    // are the same height. Floored at 1 KiB/s, or an idle link's background
    // chatter would fill the graph. A fixed scale (m) is in bits, decimal, as
    // link speeds are; above it the graph is simply full.
    let scale = match fixed {
        Some(mbit) => mbit as f64 * 1e6 / 8.0,
        None => rx.iter().chain(tx.iter()).copied().fold(1024.0, f64::max),
    };

    let half = (inner.height.saturating_sub(2)) / 2;
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(half),
        Constraint::Length(half),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .split(inner);

    let label = |icon: &str, colour: Color, name: &str, now: f64, hist: &[f64], total: u64| {
        let peak = hist.iter().copied().fold(0.0, f64::max);
        Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{} ", icon), Style::default().fg(colour)),
            Span::styled(format!("{:<4}", name), Style::default().fg(LABEL).add_modifier(Modifier::BOLD)),
            Span::styled(format!("{:>10}", rate(now)), Style::default().fg(value_colour(now / scale * 100.0))),
            Span::styled("   peak ", Style::default().fg(DIM)),
            Span::styled(rate(peak), Style::default().fg(TEXT)),
            Span::styled("   total ", Style::default().fg(DIM)),
            Span::styled(short_bytes(total), Style::default().fg(TEXT)),
        ])
    };
    f.render_widget(Paragraph::new(label(ic.down, MINT, "RX", n.rx_bps, &rx, n.rx_total)), rows[0]);
    let buf = f.buffer_mut();
    let g = |r: Rect| Rect { x: r.x + 1, width: r.width.saturating_sub(2), ..r };
    graph(buf, g(rows[1]), &rx.iter().map(|b| b / scale).collect::<Vec<_>>(), true);
    graph(buf, g(rows[2]), &tx.iter().map(|b| b / scale).collect::<Vec<_>>(), false);
    f.render_widget(Paragraph::new(label(ic.up, AMBER, "TX", n.tx_bps, &tx, n.tx_total)), rows[3]);
}

// ────────────────────────── processes ──────────────────────────

struct Col {
    key: Option<SortKey>,
    head: &'static str,
    width: usize,
    right: bool,
}

const CPU_BAR: usize = 5;

fn columns() -> [Col; 10] {
    [
        Col { key: Some(SortKey::Pid), head: "PID", width: 8, right: true },
        Col { key: Some(SortKey::Where), head: "WHERE", width: 9, right: false },
        Col { key: Some(SortKey::User), head: "USER", width: 10, right: false },
        // PROCESS takes whatever is left.
        Col { key: Some(SortKey::Name), head: "PROCESS", width: 0, right: false },
        Col { key: Some(SortKey::Nice), head: "NI", width: 3, right: true },
        Col { key: Some(SortKey::Threads), head: "THR", width: 5, right: true },
        Col { key: Some(SortKey::Time), head: "TIME", width: 9, right: true },
        Col { key: Some(SortKey::Cpu), head: "CPU%", width: CPU_BAR + 8, right: true },
        Col { key: Some(SortKey::Mem), head: "MEM", width: 8, right: true },
        Col { key: None, head: "MEM%", width: 6, right: true },
    ]
}

/// The parts of a guest row's PROCESS cell, lined up across all guest rows:
/// the `+N` marker, the name, the cores, the memory and the network rates
/// (each of the two), in cells. A zero width is a part left out.
#[derive(Debug, PartialEq)]
struct GuestCols {
    mark: usize,
    name: usize,
    cores: usize,
    mem: usize,
    net: usize,
}

impl GuestCols {
    /// The cells the cores, memory and network parts take after the name,
    /// each with its two-cell gap.
    fn after_name(&self) -> usize {
        [self.cores, self.mem, self.net, self.net].into_iter().filter(|w| *w > 0).map(|w| w + 2).sum()
    }
}

/// The shortest a name is cut to before the cores, then the memory, then the
/// network rates give way.
const GUEST_NAME_MIN: usize = 8;

/// Cells for one network rate (`short_bytes` gives at most 5: "1023M").
const GUEST_NET_W: usize = 5;

/// Fits the guest rows' parts into a PROCESS column `width` cells wide. On a
/// narrow terminal the name is cut first, down to `GUEST_NAME_MIN`; then the
/// cores are left out, then the memory, then the network rates.
fn guest_cols(rows: &[Row], width: usize) -> GuestCols {
    let widest = |f: &dyn Fn(&Row) -> usize| rows.iter().filter(|r| r.guest).map(f).max().unwrap_or(0);
    let mark = widest(&|r| format!("+{} ", r.children).chars().count());
    let name = widest(&|r| r.p.comm.chars().count());
    let alloc = |r: &Row, second: bool| {
        r.alloc.as_ref().map_or(0, |(c, m)| if second { m } else { c }.chars().count())
    };
    let cores = widest(&|r| alloc(r, false));
    let mem = widest(&|r| alloc(r, true));
    // Rates only when some guest has an interface to read them from.
    let net = if rows.iter().any(|r| r.guest && r.net.is_some()) { GUEST_NET_W } else { 0 };
    for (cores, mem, net) in [(cores, mem, net), (0, mem, net), (0, 0, net)] {
        let g = GuestCols { mark, name, cores, mem, net };
        let room = width.saturating_sub(mark + g.after_name());
        if room >= name.min(GUEST_NAME_MIN) {
            return GuestCols { name: name.min(room), ..g };
        }
    }
    GuestCols { mark, name: name.min(width.saturating_sub(mark)), cores: 0, mem: 0, net: 0 }
}

/// The narrowest the PROCESS column is drawn.
const PROC_NAME_MIN: usize = 8;

/// The columns left out, one at a time, when the table is wider than its box:
/// TIME, then THR, then NI. CPU%, MEM and MEM% always stay.
const PROC_DROP_ORDER: [usize; 3] = [6, 5, 4];

/// Fits the process table into a box `inner` cells wide: which columns are
/// shown, and the PROCESS width. The budget is every shown column, a one-cell
/// gap between each pair and a cell of padding at each end. None when even
/// the reduced table does not fit.
fn proc_layout(inner: usize) -> Option<([bool; 10], usize)> {
    let cols = columns();
    let mut shown = [true; 10];
    let need = |shown: &[bool; 10]| {
        let n = shown.iter().filter(|s| **s).count();
        let widths: usize = cols.iter().zip(shown).filter(|(_, s)| **s).map(|(c, _)| c.width).sum();
        widths + (n - 1) + 2
    };
    let mut drop = PROC_DROP_ORDER.iter();
    while need(&shown) + PROC_NAME_MIN > inner {
        shown[*drop.next()?] = false;
    }
    Some((shown, inner - need(&shown)))
}

/// The narrowest inner width `proc_layout` accepts.
fn proc_min_width() -> usize {
    (0..).find(|w| proc_layout(*w).is_some()).unwrap_or(0)
}

/// Height of the detail box inside the process box.
const DETAIL_H: u16 = 9;

fn draw_procs(f: &mut Frame, area: Rect, v: &View) -> Hit {
    let ic = icons(v.icons);
    let mut title = title_span(ic.procs, "processes").to_vec();
    title.push(Span::styled(format!(" · {} ", v.rows.len()), Style::default().fg(DIM)));
    if v.guests {
        title.push(Span::styled("· guests first ", Style::default().fg(TITLE)));
    }
    if v.tree {
        title.push(Span::styled("· tree ", Style::default().fg(TITLE)));
    }
    title.push(Span::styled(
        if v.per_core { "· cpu % of one thread " } else { "· cpu % of the machine " },
        Style::default().fg(DIM),
    ));
    if !v.kernel_threads {
        title.push(Span::styled("· kernel threads hidden ", Style::default().fg(DIM)));
    }
    if v.list_paused {
        title.push(Span::styled("· list paused ", Style::default().fg(WARN).add_modifier(Modifier::BOLD)));
    }
    if v.editing || !v.filter.is_empty() {
        title.push(Span::styled(format!("{} ", ic.filter), Style::default().fg(AMBER)));
        title.push(Span::styled(
            format!("{}{} ", v.filter, if v.editing { "▏" } else { "" }),
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ));
    }
    let block = boxed(title);
    let mut inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 2 {
        return Hit::default();
    }
    let Some((shown, flex)) = proc_layout(inner.width as usize) else {
        // Too narrow even without TIME, THR and NI: say so rather than draw
        // columns across the border.
        let border = (area.width - inner.width) as usize;
        let msg = format!(" widen to {} columns for the process list", proc_min_width() + border);
        put(f.buffer_mut(), inner.x, inner.y, inner.width as usize, &msg, Style::default().fg(DIM));
        return Hit::default();
    };

    if let Some(d) = v.app.detail.as_ref() {
        if inner.height > DETAIL_H + 4 {
            draw_detail(f, Rect { height: DETAIL_H, ..inner }, d, v);
            inner = Rect { y: inner.y + DETAIL_H, height: inner.height - DETAIL_H, ..inner };
        }
    }

    let cols = columns();
    let mut gcols = guest_cols(v.rows, flex);
    // The cores, memory and network rates come out of the PROCESS column,
    // which keeps its minimum for the processes listed under a guest: cores
    // give way first, then memory, then the rates, as in `guest_cols`.
    if flex < gcols.after_name() + PROC_NAME_MIN {
        gcols.cores = 0;
    }
    if flex < gcols.after_name() + PROC_NAME_MIN {
        gcols.mem = 0;
    }
    if flex < gcols.after_name() + PROC_NAME_MIN {
        gcols.net = 0;
    }
    let allocation_width = gcols.after_name();
    // A column left out has no width, so nothing is drawn for it.
    let mut widths: [usize; 10] = std::array::from_fn(|i| match (shown[i], cols[i].width) {
        (false, _) => 0,
        (true, 0) => flex,
        (true, w) => w,
    });
    let mut xs = [0u16; 10];
    let mut allocation_x = 0;
    if v.guests {
        let name_room = flex - allocation_width;
        widths[3] = if v.guest_metrics_right { name_room } else { name_room.min(32) };
    }
    let order = if v.guests && !v.guest_metrics_right {
        [0, 1, 2, 3, 7, 8, 9, 4, 5, 6]
    } else {
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
    };
    let mut next_x = inner.x + 1;
    for i in order {
        // A column left out takes its gap with it.
        if !shown[i] {
            continue;
        }
        xs[i] = next_x;
        next_x += widths[i] as u16 + 1;
        let before_allocation = if v.guest_metrics_right { 3 } else { 9 };
        if v.guests && i == before_allocation {
            allocation_x = next_x;
            next_x += allocation_width as u16;
        }
    }

    let buf = f.buffer_mut();
    let y = inner.y;
    for (i, c) in cols.iter().enumerate() {
        let sorted = c.key == Some(v.sort);
        let head = if sorted { format!("{}{}", c.head, if v.desc { "▼" } else { "▲" }) } else { c.head.to_string() };
        let s = if c.right { format!("{:>w$}", head, w = widths[i]) } else { format!("{:<w$}", head, w = widths[i]) };
        let style = if sorted { Style::default().fg(TITLE).add_modifier(Modifier::BOLD) } else { Style::default().fg(DIM) };
        put(buf, xs[i], y, widths[i], &s, style);
    }

    let page = (inner.height - 1) as usize;
    let hit = Hit { rows: Rect { y: inner.y + 1, height: page as u16, ..inner } };
    let colours = ramp_cells(CPU_BAR);
    let threads = v.app.threads.max(1) as f64;
    if gcols.cores > 0 && v.guests {
        put(buf, allocation_x, y, gcols.cores, "CORES", Style::default().fg(DIM));
    }
    if gcols.mem > 0 && v.guests {
        let mem_x = allocation_x + if gcols.cores > 0 { gcols.cores as u16 + 2 } else { 0 };
        put(buf, mem_x, y, gcols.mem, "ALLOC", Style::default().fg(DIM));
    }
    // The rates sit after the cores and memory: the guest's own view, what
    // it received and what it sent, per second.
    let net_x = allocation_x + [gcols.cores, gcols.mem].into_iter().filter(|w| *w > 0).map(|w| w as u16 + 2).sum::<u16>();
    if gcols.net > 0 && v.guests {
        put(buf, net_x, y, gcols.net, &format!("{:>w$}", "RX/s", w = gcols.net), Style::default().fg(DIM));
        put(buf, net_x + gcols.net as u16 + 2, y, gcols.net, &format!("{:>w$}", "TX/s", w = gcols.net), Style::default().fg(DIM));
    }
    for (row, r) in v.rows.iter().skip(v.offset).take(page).enumerate() {
        let p = &*r.p;
        let y = inner.y + 1 + row as u16;
        let selected = v.offset + row == v.selected;
        if selected {
            buf.set_style(Rect { x: inner.x, y, width: inner.width, height: 1 }, Style::default().bg(SELECT));
        }
        let bold = |s: Style| if selected { s.add_modifier(Modifier::BOLD) } else { s };
        let right = |i: usize, s: String| format!("{:>w$}", s, w = widths[i]);
        // A collapsed node stands for its subtree: its figures are the sums.
        let (cpu_raw, rss) = r.sub.unwrap_or((p.cpu_pct, p.rss));
        let cpu = if v.per_core { cpu_raw } else { cpu_raw / threads };
        let mem_pct = if r.sub.is_some() && v.app.mem.total > 0 {
            rss as f64 / v.app.mem.total as f64 * 100.0
        } else {
            p.mem_pct
        };

        // A guest row has no PID, owner or nice value of its own.
        if !r.guest {
            put(buf, xs[0], y, widths[0], &right(0, p.pid.to_string()), Style::default().fg(DIM));
        }
        put(
            buf,
            xs[1],
            y,
            widths[1],
            p.container.as_deref().unwrap_or("host"),
            Style::default().fg(if p.container.is_some() { BLUE } else { DIM }),
        );
        let user_colour = if p.user == "root" { AMBER } else { LABEL };
        if !r.guest {
            put(buf, xs[2], y, widths[2], &p.user, Style::default().fg(user_colour));
        }

        // Tree connectors, a fold marker, then the name in full colour and
        // the arguments dimmed after it; kernel threads in brackets, as ps
        // shows them.
        let mut x = xs[3];
        let end = xs[3] + widths[3] as u16;
        if !r.prefix.is_empty() {
            x = put(buf, x, y, (end - x) as usize, &r.prefix, Style::default().fg(TRACK));
        }
        let start = x;
        if (v.tree || r.guest) && r.children > 0 {
            let mark = if r.collapsed { format!("+{} ", r.children) } else { "- ".into() };
            x = put(buf, x, y, (end - x) as usize, &mark, Style::default().fg(if r.collapsed { AMBER } else { CHROME }));
        }
        let name = if p.kernel { format!("[{}]", p.comm) } else { p.comm.clone() };
        let name_colour = if r.guest {
            BLUE
        } else if p.kernel {
            DIM
        } else {
            match p.state {
                'R' => MINT,
                'D' => AMBER,
                'Z' | 'T' => WARN,
                _ => TEXT,
            }
        };
        if r.guest {
            let at = (start + gcols.mark as u16).min(end);
            let room = (end - at) as usize;
            x = put(buf, at, y, room, &cut(&name, room), bold(Style::default().fg(name_colour)));
            if let Some((cores, mem)) = &r.alloc {
                let mut ax = allocation_x;
                for (value, width) in [(cores, gcols.cores), (mem, gcols.mem)] {
                    if width > 0 {
                        put(buf, ax, y, width, &format!("{value:>width$}"), Style::default().fg(DIM));
                        ax += width as u16 + 2;
                    }
                }
            }
            if let (Some((rx, tx)), true) = (r.net, gcols.net > 0) {
                let w = gcols.net;
                // Bright while traffic flows, dim at (near) nothing.
                let colour = |b: f64| if b >= 1024.0 { TEXT } else { DIM };
                put(buf, net_x, y, w, &format!("{:>w$}", short_bytes(rx as u64)), Style::default().fg(colour(rx)));
                put(buf, net_x + w as u16 + 2, y, w, &format!("{:>w$}", short_bytes(tx as u64)), Style::default().fg(colour(tx)));
            }
        } else {
            x = put(buf, x, y, (end.saturating_sub(x)) as usize, &name, bold(Style::default().fg(name_colour)));
        }
        if !p.args.is_empty() && x + 1 < end {
            x = put(buf, x + 1, y, (end - x - 1) as usize, &p.args, Style::default().fg(DIM));
        }
        // A faint dotted line through the rest of the column leads the eye
        // from a short name across to its figures.
        if x + 2 < end {
            let n = (end - x - 2) as usize;
            put(buf, x + 1, y, n, &"·".repeat(n), Style::default().fg(TRACK));
        }

        let ni_colour = match p.nice {
            n if n < 0 => AMBER,
            n if n > 0 => BLUE,
            _ => DIM,
        };
        if !r.guest {
            put(buf, xs[4], y, widths[4], &right(4, p.nice.to_string()), Style::default().fg(ni_colour));
        }
        put(buf, xs[5], y, widths[5], &right(5, p.threads.to_string()), Style::default().fg(DIM));
        put(buf, xs[6], y, widths[6], &right(6, cpu_time(p.cpu_time_s)), Style::default().fg(DIM));

        // A small bar, against one thread or the machine, and the figure.
        bar(buf, xs[7], y, cpu.min(100.0), &colours, CPU_BAR);
        let text = if cpu >= 99.95 { format!("{:.0}", cpu) } else { format!("{:.1}", cpu) };
        put(
            buf,
            xs[7] + CPU_BAR as u16,
            y,
            widths[7] - CPU_BAR,
            &format!("{:>w$}", text, w = widths[7] - CPU_BAR),
            bold(Style::default().fg(value_colour(cpu.min(100.0)))),
        );
        put(buf, xs[8], y, widths[8], &right(8, short_bytes(rss)), Style::default().fg(TEXT));
        put(buf, xs[9], y, widths[9], &right(9, format!("{:.1}", mem_pct)), Style::default().fg(value_colour(mem_pct)));
    }
    if v.rows.is_empty() {
        put(buf, inner.x + 3, inner.y + 1, inner.width as usize, "no process matches", Style::default().fg(DIM));
    }
    hit
}

fn draw_detail(f: &mut Frame, area: Rect, d: &procs::Detail, v: &View) {
    let p = &d.last;
    let ic = icons(v.icons);
    let halves = Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)]).split(area);

    // Left: this process's CPU over time, against one thread.
    let w = halves[0].width.saturating_sub(4) as usize;
    let data: Vec<f64> = d.cpu_hist.iter().skip(d.cpu_hist.len().saturating_sub(w)).copied().collect();
    let peak = data.iter().copied().fold(0.0, f64::max);
    // A multi-threaded process can exceed one thread; the graph scales to it.
    let top = peak.max(100.0);
    let gblock = rule(vec![
        Span::styled(format!(" {} ", ic.history), Style::default().fg(DIM)),
        Span::styled(format!("{} ", p.comm), Style::default().fg(TITLE).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" peak {:.0}% · scale {:.0}%  ", peak, top), Style::default().fg(DIM)),
    ]);
    let ginner = gblock.inner(Rect { x: halves[0].x + 1, width: halves[0].width.saturating_sub(2), ..halves[0] });
    f.render_widget(gblock, Rect { x: halves[0].x + 1, width: halves[0].width.saturating_sub(2), ..halves[0] });
    graph(f.buffer_mut(), ginner, &data.iter().map(|c| c / top).collect::<Vec<_>>(), true);

    // Right: the facts.
    let k = |s: &str| Span::styled(format!("{:<9}", s), Style::default().fg(DIM));
    let t = |s: String| Span::styled(s, Style::default().fg(TEXT));
    let gap = || Span::raw("   ");
    let uptime = v.app.uptime_s;
    let started = (uptime - p.start as f64 / v.app.procs.clk_tck).max(0.0);
    let status = if d.alive {
        Span::styled(procs::state_name(p.state), Style::default().fg(if p.state == 'R' { MINT } else { TEXT }))
    } else {
        Span::styled("exited", Style::default().fg(WARN).add_modifier(Modifier::BOLD))
    };
    let io = match (d.io, d.io_rate) {
        (Some((r, w)), rates) => {
            let (rr, wr) = rates.unwrap_or((0.0, 0.0));
            format!("read {} ({})   written {} ({})", short_bytes(r), rate(rr), short_bytes(w), rate(wr))
        }
        (None, _) => "not readable — needs root".into(),
    };
    let lines = vec![
        Line::from(vec![
            Span::raw(" "),
            Span::styled(format!("{} ", p.pid), Style::default().fg(TITLE).add_modifier(Modifier::BOLD)),
            Span::styled(p.comm.clone(), Style::default().fg(TEXT).add_modifier(Modifier::BOLD)),
            Span::raw("   "),
            status,
            Span::styled("   Enter closes", Style::default().fg(CHROME)),
        ]),
        Line::from(vec![
            Span::raw(" "),
            k("parent"),
            t(format!("{} {}", p.ppid, d.parent.as_deref().unwrap_or("?"))),
            gap(),
            k("user"),
            t(p.user.clone()),
            gap(),
            k("where"),
            t(p.container.clone().unwrap_or_else(|| "host".into())),
        ]),
        Line::from(vec![
            Span::raw(" "),
            k("running"),
            t(duration(started)),
            gap(),
            k("cpu time"),
            t(cpu_time(p.cpu_time_s)),
            gap(),
            k("nice"),
            t(p.nice.to_string()),
            gap(),
            k("threads"),
            t(p.threads.to_string()),
        ]),
        Line::from(vec![
            Span::raw(" "),
            k("memory"),
            t(format!("{} ({:.1}%)", short_bytes(p.rss), p.mem_pct)),
            gap(),
            k("cpu"),
            Span::styled(format!("{:.1}%", p.cpu_pct), Style::default().fg(value_colour(p.cpu_pct.min(100.0)))),
        ]),
        Line::from(vec![Span::raw(" "), k("disk io"), t(io)]),
        Line::from(vec![Span::raw(" "), k("cgroup"), Span::styled(d.cgroup.clone(), Style::default().fg(LABEL))]),
        Line::from(vec![
            Span::raw(" "),
            k("command"),
            Span::styled(d.exe.clone().unwrap_or_else(|| p.comm.clone()), Style::default().fg(TEXT)),
            Span::styled(format!(" {}", p.args), Style::default().fg(DIM)),
        ]),
    ];
    f.render_widget(Paragraph::new(lines), Rect { height: area.height.saturating_sub(1), ..halves[1] });
    divider(f.buffer_mut(), Rect { y: area.bottom() - 1, height: 1, ..area });
}

// ──────────────────────────── popups ────────────────────────────

fn popup(f: &mut Frame, area: Rect, w: u16, h: u16, title: &str, colour: Color) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h };
    f.render_widget(Clear, r);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(colour))
        .title(Span::styled(format!(" {} ", title), Style::default().fg(colour).add_modifier(Modifier::BOLD)));
    let inner = block.inner(r);
    f.render_widget(block, r);
    inner
}

fn who(p: &Proc) -> Line<'static> {
    Line::from(vec![
        Span::styled("  PID ", Style::default().fg(DIM)),
        Span::styled(p.pid.to_string(), Style::default().fg(TEXT).add_modifier(Modifier::BOLD)),
        Span::raw("  "),
        Span::styled(p.comm.clone(), Style::default().fg(TEXT).add_modifier(Modifier::BOLD)),
        Span::styled(format!("  {}", p.user), Style::default().fg(DIM)),
    ])
}

fn draw_signal(f: &mut Frame, area: Rect, p: &Proc) {
    let inner = popup(f, area, 64, 11, "send signal", WARN);
    let mut lines = vec![Line::from(""), who(p), Line::from("")];
    for row in procs::SIGNALS.chunks(4) {
        let mut spans = vec![Span::raw("  ")];
        for (key, _, name, num) in row {
            spans.push(Span::styled(key.to_string(), Style::default().fg(TITLE).add_modifier(Modifier::BOLD)));
            spans.push(Span::styled(format!(" {:<6}", name), Style::default().fg(LABEL)));
            spans.push(Span::styled(format!("{:<4}", num), Style::default().fg(DIM)));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("  any other key cancels", Style::default().fg(DIM))));
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_renice(f: &mut Frame, area: Rect, p: &Proc, n: i32) {
    let inner = popup(f, area, 56, 9, "renice", AMBER);
    let lines = vec![
        Line::from(""),
        who(p),
        Line::from(""),
        Line::from(vec![
            Span::styled("  nice ", Style::default().fg(DIM)),
            Span::styled(format!("{}", p.nice), Style::default().fg(TEXT)),
            Span::styled("  →  ", Style::default().fg(DIM)),
            Span::styled(format!("{:+}", n), Style::default().fg(AMBER).add_modifier(Modifier::BOLD)),
            Span::styled("   (-20 highest … 19 lowest)", Style::default().fg(DIM)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "  ↑ ↓ or + -  change    Enter  apply    Esc  cancel",
            Style::default().fg(DIM),
        )),
    ];
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_disk_menu(f: &mut Frame, area: Rect, items: &[(String, String, bool)], cursor: usize) {
    let name_w = items.iter().map(|i| i.0.chars().count()).max().unwrap_or(4).clamp(12, 40);
    let w = (name_w as u16 + 22).max(66);
    // Two lines of help and a blank above and below the list.
    let room = area.height.saturating_sub(7).max(1) as usize;
    let h = items.len().min(room) as u16 + 7;
    let inner = popup(f, area, w, h, "disks", TITLE);
    let top = cursor.saturating_sub(room.saturating_sub(1));
    let mut lines = vec![Line::from("")];
    for (i, (name, fs, shown)) in items.iter().enumerate().skip(top).take(room) {
        let sel = i == cursor;
        let mark = if *shown { "[x]" } else { "[ ]" };
        let fg = if *shown { TEXT } else { DIM };
        let mut name_style = Style::default().fg(fg);
        if sel {
            name_style = name_style.bg(SELECT).add_modifier(Modifier::BOLD);
        }
        lines.push(Line::from(vec![
            Span::styled(if sel { "  ▶ " } else { "    " }, Style::default().fg(AMBER)),
            Span::styled(format!("{} ", mark), Style::default().fg(if *shown { MINT } else { DIM })),
            Span::styled(format!(" {:<w$} ", tail(name, name_w), w = name_w), name_style),
            Span::styled(format!(" {}", fs), Style::default().fg(DIM)),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  ↑ ↓  select    space  show / hide    Shift+↑ ↓ or + -  move",
        Style::default().fg(DIM),
    )));
    lines.push(Line::from(Span::styled(
        "  r  default order, all shown    Esc d q  close    Shift+W  save",
        Style::default().fg(DIM),
    )));
    f.render_widget(Paragraph::new(lines), inner);
}

/// The help window's text: (keys, what they do). A blank key starts a section.
/// Every key istop answers to is here, menus included.
pub fn help_lines(vim: bool) -> Vec<(&'static str, &'static str)> {
    let mut v = vec![
        ("", "general"),
        ("q  Ctrl+C", "quit"),
        ("Esc", "clear filter, else close details, else quit"),
        ("?  F1", "this help; any other key closes it"),
        ("↑ ↓ PgUp PgDn", "in this help: scroll (Home End: top, bottom)"),
        ("space", "pause sampling (in tree view: fold)"),
        ("+ =   - _", "faster / slower refresh (tree view: unfold / fold)"),
        ("1 2 3 4", "show or hide the cpu, memory, network, process box"),
        ("d", "disks menu: choose and order the disks shown"),
        ("z", "ZFS pool r/w: disks, or disks and ARC (violet)"),
        ("s", "damped or raw bars"),
        ("i", "Nerd Font icons or ASCII"),
        ("Shift+W", "save current settings to the config file"),
        ("Ctrl+Z", "suspend; fg resumes"),
        ("", "processes"),
        ("↑ ↓ PgUp PgDn", "select"),
        ("Home End", "first / last"),
        ("← →", "sort column"),
        ("r", "reverse the sort"),
        ("/  f", "filter: type to narrow, Backspace deletes"),
        ("", "  Enter keeps the filter, Esc clears it"),
        ("Delete", "clear the filter"),
        ("Enter", "detail box for the selected process, or close it"),
        ("e", "tree view"),
        ("space + -", "in the tree: fold / unfold the selected branch"),
        ("E", "fold / unfold every branch"),
        ("v", "VMs and containers first, one row each (Proxmox)"),
        ("Enter", "on a guest row: list / hide its processes"),
        ("Shift+V", "guest CPU and memory: beside name / right edge"),
        ("o", "guest order: by VMID, VMs first, containers first"),
        ("u", "pause the process list"),
        ("c", "cpu % of one thread or of the machine"),
        ("t", "show or hide kernel threads"),
        ("N", "renice the selected process"),
        ("mouse", "click selects, again opens details; wheel scrolls"),
        ("", "signal menu (k, or K with vim keys)"),
        ("letter / digit", "send the signal listed against it"),
        ("any other key", "cancel"),
        ("", "renice (N)"),
        ("↑ ↓  + = -", "raise / lower the nice value, -20 … 19"),
        ("Enter", "apply"),
        ("any other key", "cancel"),
        ("", "disks menu (d)"),
        ("↑ ↓ Home End", "select"),
        ("space  Enter", "show / hide the selected disk"),
        ("Shift+↑ ↓  + = -", "move it up / down"),
        ("r", "default order, every disk shown"),
        ("Shift+W", "save"),
        ("Esc  d  q", "close"),
        ("", "network"),
        ("n  b", "next / previous interface"),
        ("a", "back to the busiest interface"),
        ("m", "graph scale: link speed, auto, 100M … 100G below it"),
    ];
    if vim {
        v.push(("", "vim keys"));
        v.push(("j k  g G", "down, up, first, last"));
        v.push(("h l", "sort column"));
        v.push(("K", "signal menu (k moves up)"));
        v.push(("K J", "in the disks menu: move the selected disk up / down"));
    }
    v
}

/// The help window is three rows taller than its text, at most the screen.
/// How far its text can scroll on a screen `height` rows tall.
pub fn help_max_scroll(vim: bool, height: u16) -> usize {
    help_lines(vim).len().saturating_sub(height.saturating_sub(3) as usize)
}

fn draw_help(f: &mut Frame, area: Rect, vim: bool, scroll: usize) {
    let items = help_lines(vim);
    let h = (items.len() as u16 + 3).min(area.height);
    let scroll = scroll.min(help_max_scroll(vim, area.height));
    // Say it scrolls only when it has to.
    let title = if help_max_scroll(vim, area.height) > 0 { "help · ↑ ↓ scroll" } else { "help" };
    let inner = popup(f, area, 74, h, title, TITLE);
    let lines: Vec<Line> = items
        .into_iter()
        .skip(scroll)
        .map(|(k, what)| {
            if k.is_empty() && !what.starts_with(' ') {
                Line::from(Span::styled(format!(" {}", what), Style::default().fg(TITLE).add_modifier(Modifier::BOLD)))
            } else {
                // A blank key with indented text continues the line above.
                Line::from(vec![
                    Span::styled(format!("   {:<16}", k), Style::default().fg(AMBER)),
                    Span::styled(what.trim_start(), Style::default().fg(TEXT)),
                ])
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_lines_fit_the_help_window() {
        // 74 wide: two border cells, three cells of indent, 16 of key.
        for vim in [false, true] {
            for (k, what) in help_lines(vim) {
                assert!(k.chars().count() <= 16, "key too wide: {k}");
                assert!(what.trim_start().chars().count() <= 74 - 2 - 3 - 16, "too long: {what}");
            }
        }
    }

    #[test]
    fn help_scrolls_only_when_taller_than_the_screen() {
        let n = help_lines(false).len();
        assert_eq!(help_max_scroll(false, n as u16 + 3), 0);
        assert_eq!(help_max_scroll(false, 24), n - 21);
    }

    /// The symbols a stacked bar draws, as one string.
    fn stacked_symbols(parts: &[f64], total: f64, width: usize) -> String {
        let s = Stack {
            parts: parts.iter().map(|v| (*v, BLUE, "█")).collect(),
            total,
            marker: None,
            keep_thin: true,
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, width as u16, 1));
        stacked_bar(&mut buf, 0, 0, &s, width);
        (0..width as u16).map(|x| buf[(x, 0)].symbol().to_string()).collect()
    }

    #[test]
    fn stacked_dividers_come_from_the_biggest_part() {
        // 10 cells: 7 + 1 + 1 filled, 1 track. Two dividers come out of the
        // first part; the one-cell parts keep their cells.
        assert_eq!(stacked_symbols(&[7.0, 1.0, 1.0], 10.0, 10), "█████│█│█░");
        // A single part has no divider.
        assert_eq!(stacked_symbols(&[5.0], 10.0, 10), "█████░░░░░");
        // Dividers fit: four parts of two cells; three parts give one each.
        assert_eq!(stacked_symbols(&[2.0, 2.0, 2.0, 2.0], 10.0, 10), "█│█│█│██░░");
    }

    #[test]
    fn dividers_never_make_a_bar_fuller() {
        // Four 10% parts on 10 cells: one cell each, nothing to spare, so the
        // dividers are left out and 40% stays four cells.
        assert_eq!(stacked_symbols(&[1.0, 1.0, 1.0, 1.0], 10.0, 10), "████░░░░░░");
        // keep_thin gives the 1% part a cell of its own; that cell counts,
        // and the divider is paid for by the big part, not added on.
        assert_eq!(stacked_symbols(&[5.0, 0.1], 10.0, 10), "████│█░░░░");
    }

    #[test]
    fn equal_parts_share_the_divider_cost() {
        // Four parts of four cells on 40: each divider comes from a
        // different part, not all three from one colour.
        let colours = [BLUE, MINT, AMBER, VIOLET];
        let s = Stack {
            parts: colours.iter().map(|c| (10.0, *c, "█")).collect(),
            total: 100.0,
            marker: None,
            keep_thin: false,
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        stacked_bar(&mut buf, 0, 0, &s, 40);
        let cells: Vec<_> = (0..40u16).map(|x| buf[(x, 0)].clone()).collect();
        let count = |c: Color| cells.iter().filter(|x| x.symbol() == "█" && x.fg == c).count();
        assert_eq!(colours.map(count), [3, 3, 3, 4]);
        assert_eq!(cells.iter().filter(|x| x.symbol() == "│").count(), 3);
        assert_eq!(cells.iter().filter(|x| x.symbol() != TRACK_CH).count(), 16);
    }

    #[test]
    fn bytes_read_compactly() {
        assert_eq!(short_bytes(0), "0B");
        assert_eq!(short_bytes(512), "512B");
        assert_eq!(short_bytes(1536), "1.50K");
        assert_eq!(short_bytes(15 << 30), "15.0G");
        assert_eq!(short_bytes(300 << 20), "300M");
    }

    #[test]
    fn cpu_time_reads_like_top() {
        assert_eq!(cpu_time(0.0), "0:00.00");
        assert_eq!(cpu_time(83.25), "1:23.25");
        assert_eq!(cpu_time(7300.0), "2h01m");
        assert_eq!(cpu_time(200_000.0), "2d07h");
    }

    #[test]
    fn grid_aims_for_the_bar_column_height() {
        // 22 threads beside 8 bar lines on a 90-wide pane: 3 columns of 8.
        assert_eq!(core_grid(22, 90, 8), (3, 8));
        // Too narrow for that many columns: grows taller instead.
        assert_eq!(core_grid(128, 90, 8), (5, 26));
    }

    #[test]
    fn graph_grows_from_the_right_and_mirrors() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 2));
        graph(&mut buf, Rect::new(0, 0, 10, 2), &[1.0, 0.5, 0.0], true);
        assert_eq!(buf[(7, 1)].symbol(), "█");
        assert_eq!(buf[(7, 0)].symbol(), "█");
        assert_eq!(buf[(8, 1)].symbol(), "█");
        assert_eq!(buf[(8, 0)].symbol(), " ");
        assert_eq!(buf[(9, 1)].symbol(), " ");
        assert_eq!(buf[(6, 1)].symbol(), " ");

        let mut down = Buffer::empty(Rect::new(0, 0, 4, 1));
        graph(&mut down, Rect::new(0, 0, 4, 1), &[0.25], false);
        // A quarter hanging from the top: the lower three quarters, reversed.
        assert_eq!(down[(3, 0)].symbol(), "▆");
        assert!(down[(3, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn guest_parts_give_way_on_a_narrow_column() {
        let proc_ = |name: &str| procs::Proc {
            pid: -1,
            ppid: 0,
            comm: name.into(),
            args: String::new(),
            kernel: false,
            user: String::new(),
            container: None,
            state: 'S',
            nice: 0,
            threads: 1,
            rss: 0,
            cpu_time_s: 0.0,
            start: 0,
            cpu_pct: 0.0,
            mem_pct: 0.0,
        };
        let a = proc_("a-rather-long-name");
        let b = proc_("db");
        let row = |p, n, c: &str, m: &str| Row {
            p: std::borrow::Cow::Borrowed(p),
            prefix: String::new(),
            children: n,
            collapsed: true,
            sub: None,
            guest: true,
            alloc: Some((c.into(), m.into())),
            net: None,
        };
        let rows = vec![row(&a, 12, "22 cores", "16.0G"), row(&b, 1, "4 cores", "512M")];
        // "+12 " 4, name 18, cores 8 + 2, memory 5 + 2: 39 cells in all.
        let g = |name, cores, mem, net| GuestCols { mark: 4, name, cores, mem, net };
        assert_eq!(guest_cols(&rows, 60), g(18, 8, 5, 0));
        assert_eq!(guest_cols(&rows, 30), g(9, 8, 5, 0));
        assert_eq!(guest_cols(&rows, 20), g(9, 0, 5, 0));
        assert_eq!(guest_cols(&rows, 10), g(6, 0, 0, 0));
        // With network rates (two of 5 + 2) they give way last: cores, then
        // memory, then the rates.
        let mut rows = rows;
        rows[0].net = Some((1.0, 2.0));
        assert_eq!(guest_cols(&rows, 60), g(18, 8, 5, 5));
        assert_eq!(guest_cols(&rows, 34), g(9, 0, 5, 5));
        assert_eq!(guest_cols(&rows, 26), g(8, 0, 0, 5));
        assert_eq!(guest_cols(&rows, 12), g(8, 0, 0, 0));
        assert_eq!(cut("a-rather-long-name", 8), "a-rathe…");
        assert_eq!(cut("db", 8), "db");
    }

    #[test]
    fn process_columns_give_way_in_order() {
        // Full table: 71 cells of fixed columns, 9 gaps, 2 padding, 8 name.
        assert_eq!(proc_layout(90), Some(([true; 10], 8)));
        assert_eq!(proc_layout(100).map(|l| l.1), Some(18));
        // 80 columns (78 inside the box): TIME, then THR, give way.
        let (shown, flex) = proc_layout(78).unwrap();
        assert_eq!(shown, [true, true, true, true, true, false, false, true, true, true]);
        assert_eq!(flex, 12);
        // Without TIME, THR and NI the table needs 70 cells; below that, none.
        assert_eq!(proc_min_width(), 70);
        assert_eq!(proc_layout(70).map(|l| l.0[4]), Some(false));
        assert_eq!(proc_layout(69), None);
    }

    /// The process box drawn `width` columns wide: guests (beside the name or
    /// at the right edge with `right`) or the flat list. Rows 1-4 as text.
    fn render_procs(width: u16, guests: bool, right: bool) -> Vec<String> {
        let app = App::new();
        let proc_ = |name: &str, pid: i32, container: &str| Proc {
            pid,
            ppid: 0,
            comm: name.into(),
            args: String::new(),
            kernel: false,
            user: "root".into(),
            container: Some(container.into()),
            state: 'S',
            nice: 0,
            threads: 7,
            rss: 3 << 30,
            cpu_time_s: 1234.5,
            start: 0,
            cpu_pct: 12.3,
            mem_pct: 23.4,
        };
        let row = |p: Proc, guest: bool, alloc: Option<(&str, &str)>| Row {
            p: std::borrow::Cow::Owned(p),
            prefix: String::new(),
            children: usize::from(guest),
            collapsed: false,
            sub: None,
            guest,
            alloc: alloc.map(|(c, m)| (c.into(), m.into())),
            net: None,
        };
        let child = proc_("proxmox-backup", 4242, "CT 1050");
        let rows = if guests {
            vec![
                row(proc_("pbs", -1, "CT 1050"), true, Some(("4 cores", "8.0G"))),
                row(child, false, None),
                row(proc_("vm-web", -1, "VM 1061"), true, Some(("22 cores", "16.0G"))),
            ]
        } else {
            vec![row(child, false, None)]
        };
        let v = View {
            app: &app,
            smooth: false,
            icons: false,
            interval_ms: 1000,
            paused: false,
            rows: &rows,
            selected: usize::MAX,
            offset: 0,
            sort: SortKey::Cpu,
            desc: true,
            tree: false,
            guests,
            guest_metrics_right: right,
            // Per thread, so the figures do not depend on this machine.
            per_core: true,
            filter: "",
            editing: false,
            net: None,
            net_scale: NetScale::Link,
            zfs_io: ZfsIo::Disk,
            popup: None,
            status: None,
            kernel_threads: true,
            list_paused: false,
            boxes: Boxes::ALL,
            clock: None,
            disks: vec![],
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 6)).unwrap();
        term.draw(|f| {
            draw_procs(f, f.area(), &v);
        })
        .unwrap();
        let buf = term.backend().buffer().clone();
        (1..5).map(|y| (0..width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect()
    }

    const LAYOUTS: [(bool, bool); 3] = [(false, false), (true, false), (true, true)];

    #[test]
    fn process_table_keeps_cpu_and_memory_at_80_columns() {
        for (guests, right) in LAYOUTS {
            let lines = render_procs(80, guests, right);
            let head = &lines[0];
            assert!(head.contains("CPU%") && head.contains(" MEM ") && head.contains("MEM%"), "{head}");
            assert!(!head.contains("TIME") && !head.contains("THR") && head.contains("NI"), "{head}");
            let rows = if guests { 4 } else { 2 };
            for l in &lines[..rows] {
                assert!(l.ends_with('│'), "border overwritten: {l}");
            }
            for l in &lines[1..rows] {
                assert!(l.contains("12.3") && l.contains("3.00G") && l.contains("23.4"), "{l}");
            }
        }
        // Shift+V still decides where the live figures go: beside the name,
        // before NI; or at the right edge, after it.
        let at = |h: &str, s: &str| h.find(s).unwrap();
        let beside = &render_procs(80, true, false)[0];
        assert!(at(beside, "CPU%") < at(beside, " NI"), "{beside}");
        let right = &render_procs(80, true, true)[0];
        assert!(at(right, " NI") < at(right, "CPU%"), "{right}");
    }

    #[test]
    fn process_table_says_so_when_too_narrow() {
        // 72 columns: the reduced table just fits.
        for (guests, right) in LAYOUTS {
            let lines = render_procs(72, guests, right);
            assert!(lines[1].contains("23.4") && lines[1].ends_with('│'), "{}", lines[1]);
            assert!(!lines[0].contains("NI"), "{}", lines[0]);
        }
        // 71 columns: a message instead of columns across the border.
        for (guests, right) in LAYOUTS {
            let lines = render_procs(71, guests, right);
            assert!(lines[0].contains("widen to 72 columns"), "{}", lines[0]);
            assert!(lines.iter().all(|l| l.ends_with('│')));
        }
    }

    #[test]
    fn process_table_is_unchanged_at_92_columns() {
        let flat = render_procs(92, false, false);
        assert_eq!(flat[0], "│      PID WHERE     USER       PROCESS   NI   THR      TIME         CPU%▼      MEM   MEM% │");
        assert_eq!(flat[1], "│     4242 CT 1050   root       proxmox-   0     7  20:34.50 ▋░░░░    12.3    3.00G   23.4 │");
        let beside = render_procs(92, true, false);
        assert_eq!(beside[0], "│      PID WHERE     USER       PROCESS          CPU%▼      MEM   MEM%  NI   THR      TIME │");
        assert_eq!(beside[1], "│          CT 1050              -  pbs   ▋░░░░    12.3    3.00G   23.4         7  20:34.50 │");
        let right = render_procs(92, true, true);
        assert_eq!(right[0], "│      PID WHERE     USER       PROCESS   NI   THR      TIME         CPU%▼      MEM   MEM% │");
        assert_eq!(right[3], "│          VM 1061              -  vm-w…         7  20:34.50 ▋░░░░    12.3    3.00G   23.4 │");
    }

    #[test]
    fn paths_keep_their_end() {
        assert_eq!(tail("/var/lib/vz", 20), "/var/lib/vz");
        assert_eq!(tail("/mnt/pve/backup-store", 10), "…kup-store");
    }
}
