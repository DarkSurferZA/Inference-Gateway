//! Interactive terminal dashboard (ratatui), shown when stdout is a terminal
//! (or with --tui). Renders gateway state, catalog, traffic stats, system
//! resources and a log tail; plain line logging is used otherwise.
//!
//! Keys: q quit (graceful shutdown) · r refresh catalog
//!       s stop active engine, m cycle mode — both require a second press.

use crate::engine::{self, EngineKind, Gateway};
use crate::log;
use crate::metrics;
use crate::sysmon::Snapshot;
use crate::warnlog;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Sparkline};
use ratatui::Terminal;
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
}

pub fn run(gw: Arc<Gateway>, snap: Arc<Mutex<Snapshot>>) {
    if enable_raw_mode().is_err() {
        warnlog!("TUI: cannot enable raw mode; continuing with line logging");
        return;
    }
    let mut stdout = io::stdout();
    if execute!(stdout, EnterAlternateScreen).is_err() {
        let _ = disable_raw_mode();
        warnlog!("TUI: cannot enter alternate screen; continuing with line logging");
        return;
    }
    let backend = CrosstermBackend::new(stdout);
    let mut term = match Terminal::new(backend) {
        Ok(t) => t,
        Err(e) => {
            let _ = disable_raw_mode();
            warnlog!("TUI: cannot initialize terminal ({}); continuing with line logging", e);
            return;
        }
    };
    log::set_tui_active(true);

    let mut state = TuiState::default();
    loop {
        if let Err(e) = term.draw(|f| ui(f, &gw, &snap, &mut state)) {
            warnlog!("TUI: draw failed ({}); falling back to line logging", e);
            break;
        }
        if let Ok(true) = event::poll(Duration::from_millis(250)) {
            if let Ok(Event::Key(k)) = event::read() {
                if k.kind == KeyEventKind::Press {
                    handle_key(&gw, k.code, &mut state);
                }
            }
        }
        if state
            .confirm
            .map(|(_, t)| t.elapsed() > Duration::from_secs(3))
            .unwrap_or(false)
        {
            state.confirm = None;
        }
        if state
            .status
            .as_ref()
            .map(|(_, t)| t.elapsed() > Duration::from_secs(6))
            .unwrap_or(false)
        {
            state.status = None;
        }
    }
    log::set_tui_active(false);
    restore_terminal();
}

#[derive(Default)]
struct TuiState {
    confirm: Option<(char, Instant)>,
    status: Option<(String, Instant)>,
    catalog_scroll: usize,
}

fn set_status(state: &mut TuiState, msg: &str) {
    state.status = Some((msg.to_string(), Instant::now()));
}

fn handle_key(gw: &Arc<Gateway>, code: KeyCode, state: &mut TuiState) {
    match code {
        KeyCode::Char(c) => {
            if c == 'q' {
                quit(gw);
                return;
            }
            if c == 'r' {
                let g = gw.clone();
                thread::spawn(move || {
                    engine::get_catalog(&g, true);
                });
                set_status(state, "catalog refresh requested");
                return;
            }
            if c == 's' || c == 'm' {
                let armed = state.confirm.map(|(k, _)| k == c).unwrap_or(false);
                if !armed {
                    state.confirm = Some((c, Instant::now()));
                    set_status(
                        state,
                        if c == 's' {
                            "press s AGAIN to STOP the active engine"
                        } else {
                            "press m AGAIN to cycle engine mode"
                        },
                    );
                    return;
                }
                state.confirm = None;
                let g = gw.clone();
                if c == 's' {
                    thread::spawn(move || {
                        if let Err(e) = engine::stop_engine(&g) {
                            warnlog!("TUI stop failed: {}", e.message);
                        }
                    });
                    set_status(state, "stop requested (drains in-flight requests)");
                } else {
                    let next = next_mode(gw.mode(), gw);
                    thread::spawn(move || {
                        if let Err(e) = engine::switch_mode(&g, next) {
                            warnlog!("TUI mode switch failed: {}", e.message);
                        }
                    });
                    set_status(state, &format!("engine mode -> {}", next.as_str()));
                }
                return;
            }
            return;
        }
        KeyCode::Up => {
            state.catalog_scroll = state.catalog_scroll.saturating_sub(1);
        }
        KeyCode::Down => {
            state.catalog_scroll = state.catalog_scroll.saturating_add(1);
        }
        KeyCode::PageUp => {
            state.catalog_scroll = state.catalog_scroll.saturating_sub(10);
        }
        KeyCode::PageDown => {
            state.catalog_scroll = state.catalog_scroll.saturating_add(10);
        }
        KeyCode::Home => {
            state.catalog_scroll = 0;
        }
        KeyCode::End => {
            state.catalog_scroll = usize::MAX;
        }
        KeyCode::Esc => {
            quit(gw);
        }
        _ => {}
    }
}

fn next_mode(cur: crate::config::EngineMode, gw: &Gateway) -> crate::config::EngineMode {
    use crate::config::EngineMode;
    let enabled = |k: EngineKind| match k {
        EngineKind::Strata => gw.cfg.engines.strata.enabled,
        EngineKind::Unsloth => gw.cfg.engines.unsloth.enabled,
        EngineKind::Basalt => gw.cfg.engines.basalt.enabled,
    };
    let allowed = |m: EngineMode| match m {
        EngineMode::Dynamic => true,
        EngineMode::Strata => enabled(EngineKind::Strata),
        EngineMode::Unsloth => enabled(EngineKind::Unsloth),
        EngineMode::Basalt => enabled(EngineKind::Basalt),
    };
    let order = [
        EngineMode::Dynamic,
        EngineMode::Strata,
        EngineMode::Unsloth,
        EngineMode::Basalt,
    ];
    let pos = order.iter().position(|m| *m == cur).unwrap_or(0);
    for step in 1..=order.len() {
        let cand = order[(pos + step) % order.len()];
        if allowed(cand) {
            return cand;
        }
    }
    EngineMode::Dynamic
}

fn quit(gw: &Arc<Gateway>) {
    log::set_tui_active(false);
    restore_terminal();
    log!("TUI quit: stopping active engine and exiting");
    engine::shutdown(gw);
    std::process::exit(0);
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------

fn ui(
    f: &mut ratatui::Frame,
    gw: &Arc<Gateway>,
    snap: &Arc<Mutex<Snapshot>>,
    state: &mut TuiState,
) {
    let area = f.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let height = area.height as usize;
    let top_h = if height < 8 {
        1
    } else if height < 16 {
        height.saturating_sub(6).max(1) as u16
    } else {
        (((height * 2) / 5).max(8))
            .min(height.saturating_sub(6))
            .max(1) as u16
    };

    let v = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(top_h),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);

    let confirm = state.confirm.as_ref().map(|(c, _)| *c);
    let status = state.status.as_ref().map(|(msg, _)| msg.clone());

    // Title line
    let up = log::unix_now() - gw.started_at;
    let title = Paragraph::new(Line::from(vec![
        Span::styled(
            format!(" inference-gateway {} ", env!("CARGO_PKG_VERSION")),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            " http://{}:{} · mode {} · up {}h{:02}m{:02}s ",
            gw.cfg.server.host,
            gw.cfg.server.port,
            gw.mode().as_str(),
            up / 3600,
            (up % 3600) / 60,
            up % 60,
        )),
    ]));
    f.render_widget(title, v[0]);

    // Active engine line
    let serving = *gw.serving.lock().unwrap();
    let queued = gw.metrics.queued_switch.load(Ordering::Relaxed);
    let active = gw.active();
    let active_line = match &active {
        Some(a) => Line::from(vec![
            Span::styled(" ACTIVE ", Style::default().fg(Color::Black).bg(Color::Cyan)),
            Span::styled(
                format!(" {} ", a.engine.as_str()),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "'{}'{} · serving {} · queued behind switch {}",
                a.target,
                a.live_model_id
                    .as_ref()
                    .map(|m| format!(" (model: {})", m))
                    .unwrap_or_default(),
                serving,
                queued,
            )),
        ]),
        None => Line::from(vec![
            Span::styled(" IDLE ", Style::default().fg(Color::Black).bg(Color::DarkGray)),
            Span::raw(" no engine running"),
        ]),
    };
    f.render_widget(Paragraph::new(active_line), v[1]);

    // Three middle panels. Use proportional widths so the dashboard fills the
    // terminal instead of staying fixed to the left edge.
    let widths = if area.width < 70 {
        [
            Constraint::Percentage(38),
            Constraint::Percentage(30),
            Constraint::Percentage(32),
        ]
    } else {
        [
            Constraint::Percentage(33),
            Constraint::Percentage(25),
            Constraint::Percentage(42),
        ]
    };
    let h = Layout::horizontal(widths).split(v[2]);
    draw_catalog(f, gw, h[0], &mut state.catalog_scroll);
    draw_traffic(f, gw, h[1]);
    draw_system(f, snap, h[2]);

    // Log tail
    let inner_h = v[3].height.saturating_sub(2) as usize;
    let lines: Vec<Line> = log::tail(inner_h)
        .into_iter()
        .map(|l| {
            let warn = l.contains(" WARN ");
            Line::from(Span::styled(
                l,
                if warn {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default()
                },
            ))
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" LOG ")),
        v[3],
    );

    // Footer
    let mut spans = vec![Span::raw(
        " q quit · r refresh · s stop engine · m cycle mode · ↑/↓/PgUp/PgDn scroll catalog (s/m need a second press) ",
    )];
    if let Some(msg) = status {
        spans.push(Span::styled(
            format!(" {} ", msg),
            Style::default()
                .fg(Color::Black)
                .bg(if confirm.is_some() { Color::Yellow } else { Color::Green }),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), v[4]);
}

fn draw_catalog(
    f: &mut ratatui::Frame,
    gw: &Arc<Gateway>,
    area: ratatui::layout::Rect,
    scroll: &mut usize,
) {
    let active = gw.active();
    let entries: Vec<String> = {
        let st = gw.state.lock().unwrap();
        match &st.catalog {
            Some(c) => c
                .entries
                .iter()
                .map(|e| {
                    let active_now = active
                        .as_ref()
                        .map(|a| a.engine == e.engine && a.target == e.target)
                        .unwrap_or(false);
                    let marker = if active_now {
                        ">"
                    } else if e.status == "loaded" {
                        "*"
                    } else {
                        "-"
                    };
                    format!(" {} {} [{}]", marker, e.id, e.status)
                })
                .collect(),
            None => vec![String::from(" (catalog empty)")],
        }
    };

    let inner_h = area.height.saturating_sub(2) as usize;
    let inner_w = area.width.saturating_sub(2) as usize;
    if inner_h == 0 {
        f.render_widget(
            Paragraph::new(Vec::<Line>::new())
                .block(Block::bordered().title(format!(" CATALOG ({}) ", entries.len()))),
            area,
        );
        return;
    }

    if entries.is_empty() {
        f.render_widget(
            Paragraph::new(vec![Line::from(Span::styled(
                clip(" (catalog empty)", inner_w),
                Style::default().fg(Color::DarkGray),
            ))])
            .block(Block::bordered().title(" CATALOG (0) ")),
            area,
        );
        return;
    }

    let needs_more_line = entries.len() > inner_h;
    let visible_rows = if needs_more_line {
        inner_h.saturating_sub(1)
    } else {
        inner_h
    };

    if visible_rows == 0 {
        let more = format!(" {} / {}", entries.len(), entries.len());
        f.render_widget(
            Paragraph::new(vec![Line::from(Span::styled(
                clip(&more, inner_w),
                Style::default().fg(Color::DarkGray),
            ))])
            .block(Block::bordered().title(format!(" CATALOG ({}) ", entries.len()))),
            area,
        );
        return;
    }

    let max_scroll = entries.len().saturating_sub(visible_rows);
    if *scroll > max_scroll {
        *scroll = max_scroll;
    }

    let start = (*scroll).min(entries.len());
    let end = (start + visible_rows).min(entries.len());

    let mut lines: Vec<Line> = entries[start..end]
        .iter()
        .map(|l| {
            let style = if l.starts_with(" >") {
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else if l.starts_with(" *") {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            Line::from(Span::styled(clip(l, inner_w), style))
        })
        .collect();

    if entries.len() > visible_rows {
        let more = format!(
            "   {}-{} / {} · {}",
            start + 1,
            end,
            entries.len(),
            if end < entries.len() { "↓ more" } else { "end" }
        );
        lines.push(Line::from(Span::styled(
            clip(&more, inner_w),
            Style::default().fg(Color::DarkGray),
        )));
    }

    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(format!(" CATALOG ({}) ", entries.len()))),
        area,
    );
}

fn draw_traffic(f: &mut ratatui::Frame, gw: &Arc<Gateway>, area: ratatui::layout::Rect) {
    let m = &gw.metrics;
    let inner_h = area.height.saturating_sub(2) as usize;
    let inner_w = area.width.saturating_sub(2) as usize;
    let spark_rows = if inner_h > 6 { 2 } else { 0 };
    let text_rows = inner_h.saturating_sub(spark_rows + if spark_rows > 0 { 1 } else { 0 });
    let serving = *gw.serving.lock().unwrap();
    let total = m.req_total.load(Ordering::Relaxed);
    let ok = m.req_ok.load(Ordering::Relaxed);
    let err = m.req_err.load(Ordering::Relaxed);
    let last = m.last_target.lock().unwrap().clone();
    let mut lines = vec![
        Line::from(clip(format!(" in-flight   {}", serving).as_str(), inner_w)),
        Line::from(clip(
            format!(" queued      {}", m.queued_switch.load(Ordering::Relaxed)).as_str(),
            inner_w,
        )),
        Line::from(clip(
            format!(" total       {} (ok {} / err {})", total, ok, err).as_str(),
            inner_w,
        )),
        Line::from(vec![
            Span::raw(" tokens      in "),
            Span::styled(
                metrics::fmt_tokens(m.tok_in.load(Ordering::Relaxed)),
                Style::default().fg(Color::Cyan),
            ),
            Span::raw("  out "),
            Span::styled(
                metrics::fmt_tokens(m.tok_out.load(Ordering::Relaxed)),
                Style::default().fg(Color::Green),
            ),
        ]),
        Line::from(clip(
            format!(" last model  {}", if last.is_empty() { "-" } else { &last }).as_str(),
            inner_w,
        )),
    ];
    if lines.len() > text_rows {
        lines.truncate(text_rows);
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" TRAFFIC ")),
        area,
    );
    if spark_rows > 0 {
        let ring: Vec<u64> = m.req_per_sec.lock().unwrap().iter().copied().collect();
        if !ring.is_empty() {
            let spark_area = Layout::vertical([
                Constraint::Min(1),
                Constraint::Length(spark_rows as u16 + 1),
            ])
            .split(area)[1];
            f.render_widget(
                Sparkline::default()
                    .block(Block::bordered().title(" req/s (2 min) "))
                    .data(&ring)
                    .style(Style::default().fg(Color::Cyan)),
                spark_area,
            );
        }
    }
}

fn pct_color(pct: f64) -> Color {
    if pct < 60.0 {
        Color::Green
    } else if pct < 85.0 {
        Color::Yellow
    } else {
        Color::Red
    }
}

fn temp_color(temp_c: f64) -> Color {
    if temp_c < 60.0 {
        Color::Green
    } else if temp_c < 75.0 {
        Color::Yellow
    } else {
        Color::Red
    }
}

fn fit_bar_width(area_width: usize, reserve: usize, max: usize) -> usize {
    let usable = area_width.saturating_sub(reserve);
    if usable <= 3 {
        usable
    } else {
        usable.min(max)
    }
}

fn clip(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= width {
        return s.to_string();
    }
    if width == 1 {
        return chars[0].to_string();
    }
    let mut out: String = chars.iter().take(width - 2).collect();
    out.push_str("..");
    out
}

fn bar(pct: f64, width: u16) -> String {
    let w = width as usize;
    let filled = ((pct / 100.0) * w as f64).round() as usize;
    format!("[{}{}]", "█".repeat(filled.min(w)), "░".repeat(w.saturating_sub(filled)))
}

fn gib(mib: u64) -> String {
    if mib >= 1024 {
        format!("{:.1}G", mib as f64 / 1024.0)
    } else {
        format!("{}M", mib)
    }
}

fn draw_system(f: &mut ratatui::Frame, snap: &Arc<Mutex<Snapshot>>, area: ratatui::layout::Rect) {
    let s = snap.lock().unwrap().clone();
    let aw = area.width as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = Vec::new();

    let memory_lines = if s.mem_total_mib > 0 {
        if s.swap_total_mib > 0 {
            2
        } else {
            1
        }
    } else {
        1
    };
    let gpu_lines = if s.gpus.is_empty() { 1 } else { s.gpus.len() * 2 };

    if !s.cores.is_empty() {
        let color = pct_color(s.cpu_total_pct);
        let total_bar = fit_bar_width(aw, 13, 28);
        lines.push(Line::from(vec![
            Span::raw(" CPU  "),
            Span::styled(
                bar(s.cpu_total_pct, total_bar as u16),
                Style::default().fg(color),
            ),
            Span::raw(" "),
            Span::styled(format!("{:>3.0}%", s.cpu_total_pct), Style::default().fg(color)),
        ]));

        // Per-core bars, as many as fit without pushing RAM/swap/GPU off-screen.
        let reserve_more_line = if s.cores.len() > 1 { 1 } else { 0 };
        let core_room = inner_h
            .saturating_sub(1 /*cpu total*/ + memory_lines + gpu_lines + reserve_more_line);
        let core_bar = fit_bar_width(aw, 11, 24);
        for (i, pct) in s.cores.iter().take(core_room).enumerate() {
            let color = pct_color(*pct);
            lines.push(Line::from(vec![
                Span::styled(format!(" c{:02} ", i), Style::default().fg(Color::DarkGray)),
                Span::styled(bar(*pct, core_bar as u16), Style::default().fg(color)),
                Span::raw(" "),
                Span::styled(format!("{:>3.0}%", pct), Style::default().fg(color)),
            ]));
        }
        if s.cores.len() > core_room {
            lines.push(Line::from(Span::styled(
                clip(
                    &format!("      ... {} more cores", s.cores.len() - core_room),
                    aw.saturating_sub(2),
                ),
                Style::default().fg(Color::DarkGray),
            )));
        }
    }

    if s.mem_total_mib > 0 {
        let used_mib = s.mem_total_mib.saturating_sub(s.mem_avail_mib);
        let used_pct = 100.0 * used_mib as f64 / s.mem_total_mib as f64;
        let ram_color = pct_color(used_pct);
        let ram_bar = fit_bar_width(aw, 24, 20);
        lines.push(Line::from(vec![
            Span::raw(" RAM  "),
            Span::styled(
                bar(used_pct, ram_bar as u16),
                Style::default().fg(ram_color),
            ),
            Span::raw(format!(" {} (free {})", gib(used_mib), gib(s.mem_avail_mib))),
        ]));
        if s.swap_total_mib > 0 {
            let swap_pct = 100.0 * s.swap_used_mib as f64 / s.swap_total_mib as f64;
            let swap_color = pct_color(swap_pct);
            let swap_bar = fit_bar_width(aw, 18, 22);
            lines.push(Line::from(vec![
                Span::raw(" swap "),
                Span::styled(
                    bar(swap_pct, swap_bar as u16),
                    Style::default().fg(swap_color),
                ),
                Span::raw(format!(" {} / {}", gib(s.swap_used_mib), gib(s.swap_total_mib))),
            ]));
        }
    } else {
        lines.push(Line::from(Span::styled(
            " RAM  n/a",
            Style::default().fg(Color::DarkGray),
        )));
    }

    if s.gpus.is_empty() {
        lines.push(Line::from(Span::styled(
            clip(
                " GPU  n/a (no nvidia-smi / AMD sysfs found)",
                aw.saturating_sub(2),
            ),
            Style::default().fg(Color::DarkGray),
        )));
    }

    for (i, g) in s.gpus.iter().enumerate() {
        let name_w = aw.saturating_sub(26);
        let temp = match g.temp_c {
            Some(t) => Span::styled(
                format!("{:.0}C", t),
                Style::default().fg(temp_color(t)).add_modifier(Modifier::BOLD),
            ),
            None => Span::styled("n/a", Style::default().fg(Color::DarkGray)),
        };
        let util = match g.util_pct {
            Some(u) => Span::styled(format!("{:.0}%", u), Style::default().fg(pct_color(u))),
            None => Span::styled("n/a", Style::default().fg(Color::DarkGray)),
        };

        lines.push(Line::from(vec![
            Span::raw(format!(" GPU{} ", i)),
            Span::styled(clip(&g.name, name_w), Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(" "),
            temp,
            Span::raw(" "),
            util,
        ]));

        match (g.vram_used_mib, g.vram_total_mib) {
            (Some(u), Some(t)) if t > 0.0 => {
                let vram_pct = 100.0 * u / t;
                let vram_bar = fit_bar_width(aw, 18, 22);
                lines.push(Line::from(vec![
                    Span::raw("      VRAM "),
                    Span::styled(
                        bar(vram_pct, vram_bar as u16),
                        Style::default().fg(pct_color(vram_pct)),
                    ),
                    Span::raw(format!(" {} / {}", gib(u as u64), gib(t as u64))),
                ]));
            }
            _ => lines.push(Line::from(Span::styled(
                "      VRAM n/a",
                Style::default().fg(Color::DarkGray),
            ))),
        }
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" SYSTEM ")),
        area,
    );
}
