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

    let mut confirm: Option<(char, Instant)> = None;
    let mut status: Option<(String, Instant)> = None;
    loop {
        if let Err(e) = term.draw(|f| ui(f, &gw, &snap, &confirm, &status)) {
            warnlog!("TUI: draw failed ({}); falling back to line logging", e);
            break;
        }
        if let Ok(true) = event::poll(Duration::from_millis(250)) {
            if let Ok(Event::Key(k)) = event::read() {
                if k.kind == KeyEventKind::Press {
                    handle_key(&gw, k.code, &mut confirm, &mut status);
                }
            }
        }
        if confirm.map(|(_, t)| t.elapsed() > Duration::from_secs(3)).unwrap_or(false) {
            confirm = None;
        }
        if status.as_ref().map(|(_, t)| t.elapsed() > Duration::from_secs(6)).unwrap_or(false) {
            status = None;
        }
    }
    log::set_tui_active(false);
    restore_terminal();
}

fn handle_key(
    gw: &Arc<Gateway>,
    code: KeyCode,
    confirm: &mut Option<(char, Instant)>,
    status: &mut Option<(String, Instant)>,
) {
    let key = match code {
        KeyCode::Char(c) => c,
        KeyCode::Esc => {
            quit(gw);
            return;
        }
        _ => return,
    };
    let say = |msg: &str, status: &mut Option<(String, Instant)>| {
        *status = Some((msg.to_string(), Instant::now()));
    };
    match key {
        'q' => quit(gw),
        'r' => {
            let g = gw.clone();
            thread::spawn(move || {
                engine::get_catalog(&g, true);
            });
            say("catalog refresh requested", status);
        }
        's' | 'm' => {
            let armed = confirm.map(|(c, _)| c == key).unwrap_or(false);
            if !armed {
                *confirm = Some((key, Instant::now()));
                say(
                    if key == 's' {
                        "press s AGAIN to STOP the active engine"
                    } else {
                        "press m AGAIN to cycle engine mode"
                    },
                    status,
                );
                return;
            }
            *confirm = None;
            let g = gw.clone();
            if key == 's' {
                thread::spawn(move || {
                    if let Err(e) = engine::stop_engine(&g) {
                        warnlog!("TUI stop failed: {}", e.message);
                    }
                });
                say("stop requested (drains in-flight requests)", status);
            } else {
                let next = next_mode(gw.mode(), gw);
                thread::spawn(move || {
                    if let Err(e) = engine::switch_mode(&g, next) {
                        warnlog!("TUI mode switch failed: {}", e.message);
                    }
                });
                say(
                    &format!("engine mode -> {}", next.as_str()),
                    status,
                );
            }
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
    confirm: &Option<(char, Instant)>,
    status: &Option<(String, Instant)>,
) {
    let area = f.area();
    let mid_h = if area.height >= 26 { 15 } else { area.height.saturating_sub(6).max(6) };
    let v = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(mid_h),
        Constraint::Min(4),
        Constraint::Length(1),
    ])
    .split(area);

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

    // Three middle panels
    let h = Layout::horizontal([
        Constraint::Length(36),
        Constraint::Length(34),
        Constraint::Min(24),
    ])
    .split(v[2]);
    draw_catalog(f, gw, h[0]);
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
        " q quit · r refresh · s stop engine · m cycle mode (s/m need a second press) ",
    )];
    if let Some((msg, _)) = status {
        spans.push(Span::styled(
            format!(" {} ", msg),
            Style::default()
                .fg(Color::Black)
                .bg(if confirm.is_some() { Color::Yellow } else { Color::Green }),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), v[4]);
}

fn draw_catalog(f: &mut ratatui::Frame, gw: &Arc<Gateway>, area: ratatui::layout::Rect) {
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
    let mut lines: Vec<Line> = entries
        .iter()
        .take(inner_h.saturating_sub(1))
        .map(|l| {
            let style = if l.starts_with(" >") {
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else if l.starts_with(" *") {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            Line::from(Span::styled(l.clone(), style))
        })
        .collect();
    if entries.len() > lines.len() {
        lines.push(Line::from(Span::styled(
            format!("   ... {} more", entries.len() - lines.len()),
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
    let spark_rows = if inner_h > 6 { 2 } else { 0 };
    let text_rows = inner_h.saturating_sub(spark_rows + if spark_rows > 0 { 1 } else { 0 });
    let serving = *gw.serving.lock().unwrap();
    let total = m.req_total.load(Ordering::Relaxed);
    let ok = m.req_ok.load(Ordering::Relaxed);
    let err = m.req_err.load(Ordering::Relaxed);
    let last = m.last_target.lock().unwrap().clone();
    let mut lines = vec![
        Line::from(format!(" in-flight   {}", serving)),
        Line::from(format!(" queued      {}", m.queued_switch.load(Ordering::Relaxed))),
        Line::from(format!(" total       {} (ok {} / err {})", total, ok, err)),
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
        Line::from(format!(" last model  {}", if last.is_empty() { "-" } else { &last })),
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
    let mut lines: Vec<Line> = Vec::new();
    if !s.cores.is_empty() {
        lines.push(Line::from(vec![
            Span::raw(format!(" CPU  {} ", bar(s.cpu_total_pct, 10))),
            Span::styled(format!("{:>3.0}%", s.cpu_total_pct), Style::default().fg(pct_color(s.cpu_total_pct))),
        ]));
        // Per-core bars, as many as fit (leaving room for RAM/swap/GPU lines).
        let room = (area.height.saturating_sub(2) as usize)
            .saturating_sub(1 /*cpu*/ + 1 /*ram*/ + 1 /*gpu header*/)
            .saturating_sub(if s.swap_total_mib > 0 { 1 } else { 0 })
            .saturating_sub(s.gpus.len() * 2);
        for (i, pct) in s.cores.iter().take(room.max(1)).enumerate() {
            lines.push(Line::from(vec![
                Span::styled(format!(" c{:02} ", i), Style::default().fg(Color::DarkGray)),
                Span::raw(bar(*pct, 8)),
                Span::styled(format!(" {:>3.0}%", pct), Style::default().fg(pct_color(*pct))),
            ]));
        }
        if s.cores.len() > room.max(1) {
            lines.push(Line::from(Span::styled(
                format!("      ... {} more cores", s.cores.len() - room.max(1)),
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    if s.mem_total_mib > 0 {
        let used_pct = 100.0 * (s.mem_total_mib - s.mem_avail_mib) as f64 / s.mem_total_mib as f64;
        lines.push(Line::from(format!(
            " RAM  {} {} (free {})",
            bar(used_pct, 10),
            gib(s.mem_total_mib - s.mem_avail_mib),
            gib(s.mem_avail_mib)
        )));
        if s.swap_total_mib > 0 {
            lines.push(Line::from(format!(
                " swap {} {} / {}",
                bar(100.0 * s.swap_used_mib as f64 / s.swap_total_mib as f64, 10),
                gib(s.swap_used_mib),
                gib(s.swap_total_mib)
            )));
        }
    } else {
        lines.push(Line::from(" RAM  n/a"));
    }
    if s.gpus.is_empty() {
        lines.push(Line::from(Span::styled(
            " GPU  n/a (no nvidia-smi / AMD sysfs found)",
            Style::default().fg(Color::DarkGray),
        )));
    }
    for (i, g) in s.gpus.iter().enumerate() {
        lines.push(Line::from(vec![
            Span::raw(format!(" GPU{} ", i)),
            Span::styled(
                g.name.chars().take(28).collect::<String>(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                " {} {}",
                g.temp_c.map(|t| format!("{:.0}C", t)).unwrap_or_else(|| "n/a".into()),
                g.util_pct.map(|u| format!("{:.0}%", u)).unwrap_or_else(|| "n/a".into()),
            )),
        ]));
        match (g.vram_used_mib, g.vram_total_mib) {
            (Some(u), Some(t)) if t > 0.0 => lines.push(Line::from(format!(
                "      VRAM {} {} / {}",
                bar(100.0 * u / t, 10),
                gib(u as u64),
                gib(t as u64)
            ))),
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
