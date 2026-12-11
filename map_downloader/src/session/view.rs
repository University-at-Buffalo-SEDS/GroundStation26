//! Draws the terminal UI from crate::session::state (pure: state in, frame out).
use super::protocol::ProgressSnap;
use super::settings::{DEFS, Kind};
use super::state::{self, Job, PROMPT_OPTIONS, Screen, State, Status};
use crate::progress::{bytes_text, count_text, eta_text};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

const ACCENT: Color = Color::Cyan;
const GOOD: Color = Color::Green;
const WARN: Color = Color::Yellow;
const BAD: Color = Color::Red;
const DIM: Color = Color::DarkGray;

fn percent(r: f64) -> String {
    format!("{:5.1}%", (r * 100.0).clamp(0.0, 100.0))
}

/// A text progress bar `width` cells wide.
fn bar(ratio: f64, width: usize, color: Color) -> Vec<Span<'static>> {
    let ratio = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = ((ratio * width as f64).round() as usize).min(width);
    vec![
        Span::styled("█".repeat(filled), Style::new().fg(color)),
        Span::styled("░".repeat(width - filled), Style::new().fg(DIM)),
    ]
}

/// A bar line: the bar takes what the text leaves (at least 10 cells).
fn bar_line(ratio: f64, text: String, width: u16, color: Color) -> Line<'static> {
    let room = (width as usize)
        .saturating_sub(text.chars().count() + 2)
        .clamp(10, 60);
    let mut spans = bar(ratio, room, color);
    spans.push(Span::raw(" "));
    spans.push(Span::raw(text));
    Line::from(spans)
}

pub(crate) fn draw(frame: &mut Frame, s: &State) {
    let area = frame.area();
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(area);
    draw_header(frame, header, s);
    match s.screen {
        Screen::Picker => draw_picker(frame, body, s),
        Screen::Settings => draw_settings(frame, body, s),
        Screen::Main => draw_main(frame, body, s),
    }
    draw_footer(frame, footer, s);
    if s.screen == Screen::Main {
        if let Some(ask) = s.asks.front() {
            draw_ask(frame, body, ask, s.asks.len());
        } else if s.prompts.front().is_some() {
            draw_prompt(frame, body, s);
        }
    }
    if s.quit_confirm {
        draw_popup(
            frame,
            body,
            " Stop the download? ",
            vec![
                Line::raw(
                    "The work in flight finishes and is committed; everything saved is kept.",
                ),
                Line::raw("Run again later to resume."),
                Line::raw(""),
                Line::from(vec![
                    Span::styled(" y ", Style::new().fg(Color::Black).bg(WARN)),
                    Span::raw(" stop   "),
                    Span::styled(" n ", Style::new().fg(Color::Black).bg(GOOD)),
                    Span::raw(" keep going"),
                ]),
            ],
            WARN,
        );
    }
    if s.help {
        draw_help(frame, body);
    }
}

fn draw_header(frame: &mut Frame, area: Rect, s: &State) {
    let regions = match s.settings.get("regions").as_text() {
        "" => "default regions".to_owned(),
        r => format!("regions {r}"),
    };
    let title = format!(
        " GroundStation map download · {} · {regions}",
        s.settings.get("profile").as_text()
    );
    let clock = format!("{} ", s.clock);
    let pad = (area.width as usize).saturating_sub(title.chars().count() + clock.chars().count());
    let route = if s.route == "-" {
        format!("{} (configured)", s.settings.get("interface").as_text())
    } else {
        s.route.clone()
    };
    let disk = match s.disk_free {
        Some(free) => {
            let low = free < s.reserve.saturating_mul(2);
            Span::styled(
                format!(
                    "disk {} free (reserve {})",
                    bytes_text(free),
                    bytes_text(s.reserve)
                ),
                Style::new().fg(if low { WARN } else { Color::Reset }),
            )
        }
        None => Span::raw(format!(
            "disk free - (reserve {} MiB)",
            s.settings.get("min_free_mib").display()
        )),
    };
    let cap = match s.settings.get("bandwidth").as_number() {
        c if c > 0.0 => format!("cap {} MiB/s", s.settings.get("bandwidth").display()),
        _ => "no bandwidth cap".to_owned(),
    };
    let lines = vec![
        Line::from(vec![
            Span::raw(title),
            Span::raw(" ".repeat(pad)),
            Span::raw(clock),
        ])
        .style(
            Style::new()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Line::from(vec![
            Span::styled(" dataset ", Style::new().fg(DIM)),
            Span::raw(s.dataset.clone()),
            Span::styled("  route ", Style::new().fg(DIM)),
            Span::raw(route),
        ]),
        Line::from(vec![
            Span::raw(" "),
            disk,
            Span::styled("  concurrency ", Style::new().fg(DIM)),
            Span::raw(s.settings.get("concurrency").display()),
            Span::styled(" · ", Style::new().fg(DIM)),
            Span::raw(cap),
        ]),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn status_mark(status: Status) -> (&'static str, Color) {
    match status {
        Status::Waiting => ("·", DIM),
        Status::Running => ("▶", ACCENT),
        Status::Done => ("✓", GOOD),
        Status::Incomplete => ("!", WARN),
        Status::Failed(_) => ("✗", BAD),
        Status::Stopped => ("■", WARN),
        Status::Off => ("-", DIM),
    }
}

fn phase_line(s: &State, i: usize) -> Line<'static> {
    let p = &s.phases[i];
    let (mark, color) = status_mark(p.status);
    let counts = if p.planned_known {
        format!(
            "{:>11}/{:<11} {:<6}",
            count_text(p.done_units()),
            count_text(p.planned),
            p.unit
        )
    } else {
        format!("{:>11} {:<11} {:<6}", "?", "", p.unit)
    };
    let tail = match p.status {
        Status::Off => "off".to_owned(),
        Status::Done => "done".to_owned(),
        Status::Incomplete => format!("{} skipped", count_text(p.failed)),
        Status::Failed(code) => format!("failed (exit {code})"),
        Status::Stopped => "stopped".to_owned(),
        Status::Waiting | Status::Running => {
            let eta = state::phase_eta(&s.phases, i);
            let estimate = if p.own_seconds_per_unit().is_none() && p.remaining() > 0 {
                match state::unit_seconds(&s.phases, i) {
                    Some(sec) if p.unit == "chunks" && sec == state::DEFAULT_CHUNK_SECONDS => {
                        format!(" (est. {sec:.0} s/chunk)")
                    }
                    Some(_) => " (est.)".to_owned(),
                    None => String::new(),
                }
            } else {
                String::new()
            };
            format!("ETA {}{estimate}", eta_text(eta))
        }
    };
    Line::from(vec![
        Span::styled(
            format!(" {mark} "),
            Style::new().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{:<10}", p.name),
            Style::new().fg(if p.status == Status::Off {
                DIM
            } else {
                Color::Reset
            }),
        ),
        Span::raw(counts),
        Span::raw(" "),
        Span::styled(tail, Style::new().fg(DIM)),
    ])
}

fn level_eta(snap: &ProgressSnap) -> Option<f64> {
    let level = snap.levels.get(snap.current)?;
    let remaining = level.pending.saturating_sub(level.fetched);
    if remaining == 0 {
        return Some(0.0);
    }
    let fetched = snap.fetched();
    (fetched > 0 && snap.elapsed_s > 0.0)
        .then(|| remaining as f64 * snap.elapsed_s / fetched as f64)
}

fn draw_main(frame: &mut Frame, area: Rect, s: &State) {
    let phase_rows = s.phases.len() as u16;
    let [overall, phase, log] = Layout::vertical([
        Constraint::Length(phase_rows + 3),
        Constraint::Length(5),
        Constraint::Min(3),
    ])
    .areas(area);
    let inner_w = overall.width.saturating_sub(2);

    // Overall: every phase, never resets.
    let eta = state::overall_eta(&s.phases);
    let mut lines = vec![bar_line(
        s.gauge,
        format!("{}  ETA {}", percent(s.gauge), eta_text(eta)),
        inner_w,
        GOOD,
    )];
    lines.extend((0..s.phases.len()).map(|i| phase_line(s, i)));
    let title = match s.finished {
        Some(0) => " Overall: complete ".to_owned(),
        Some(_) => " Overall: finished ".to_owned(),
        None => " Overall (all phases) ".to_owned(),
    };
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(title)
                .border_style(Style::new().fg(ACCENT)),
        ),
        overall,
    );

    // The current phase and level, or the planning scan.
    let running = match s.running {
        Some(Job::Phase(i)) => Some(i),
        _ => None,
    };
    let (title, lines) = if let Some(scan) = &s.scan {
        let ratio = if scan.total == 0 {
            0.0
        } else {
            scan.checked as f64 / scan.total as f64
        };
        let layers: Vec<String> = scan
            .layers
            .iter()
            .map(|(n, f, p)| format!("{n} {} of {} saved", count_text(*f), count_text(*p)))
            .collect();
        let rate = if scan.elapsed_s > 0.0 {
            scan.checked as f64 / scan.elapsed_s
        } else {
            0.0
        };
        (
            if s.running == Some(Job::Plan) {
                " Planning: scanning saved map data ".to_owned()
            } else {
                " Scanning saved tiles ".to_owned()
            },
            vec![
                bar_line(
                    ratio,
                    format!(
                        "{}/{} {}",
                        count_text(scan.checked),
                        count_text(scan.total),
                        percent(ratio)
                    ),
                    inner_w,
                    ACCENT,
                ),
                Line::raw(format!(" {}", layers.join(" · "))),
                Line::styled(
                    format!(" {:.0} keys/s · {:.1} s", rate, scan.elapsed_s),
                    Style::new().fg(DIM),
                ),
            ],
        )
    } else if let Some(snap) = running.and_then(|i| s.phases[i].snap.as_ref()) {
        let i = running.unwrap_or(0);
        let level = snap.levels.get(snap.current).cloned().unwrap_or_default();
        let done = (level.planned.saturating_sub(level.pending) + level.fetched).min(level.planned);
        let ratio = if level.planned == 0 {
            1.0
        } else {
            done as f64 / level.planned as f64
        };
        let rate = if snap.elapsed_s > 0.0 {
            snap.fetched() as f64 / snap.elapsed_s
        } else {
            0.0
        };
        // Slow units (buildings chunks) read better per minute.
        let rate = if rate > 0.0 && rate < 1.0 {
            format!("{:.1} {}/min", rate * 60.0, snap.unit)
        } else {
            format!("{rate:.1} {}/s", snap.unit)
        };
        let mib = if snap.elapsed_s > 0.0 {
            snap.downloaded as f64 / snap.elapsed_s / (1024.0 * 1024.0)
        } else {
            0.0
        };
        let p = &s.phases[i];
        let retry_style = if snap.retrying > 0 {
            Style::new().fg(WARN)
        } else {
            Style::new()
        };
        let failed_style = if p.failed > 0 {
            Style::new().fg(BAD)
        } else {
            Style::new()
        };
        // The server the phase asks now (the buildings' Overpass host).
        let source = match s.source.as_str() {
            "" => String::new(),
            host => format!(" · from {host}"),
        };
        (
            format!(
                " Phase {}/{}: {} · {}{source} ",
                s.phases[..=i]
                    .iter()
                    .filter(|p| p.status != Status::Off)
                    .count(),
                s.phases.iter().filter(|p| p.status != Status::Off).count(),
                p.name,
                level.label
            ),
            vec![
                bar_line(
                    ratio,
                    format!(
                        "{}/{} {}  ETA {}",
                        count_text(done),
                        count_text(level.planned),
                        percent(ratio),
                        eta_text(level_eta(snap))
                    ),
                    inner_w,
                    ACCENT,
                ),
                Line::raw(format!(
                    " {rate} · {mib:.2} MiB/s · written {}",
                    bytes_text(snap.written)
                )),
                Line::from(vec![
                    Span::raw(format!(
                        " fetched {}  saved before {}  ",
                        count_text(p.fetched),
                        count_text(p.planned.saturating_sub(p.pending))
                    )),
                    Span::styled(format!("failed {}", count_text(p.failed)), failed_style),
                    Span::raw("  "),
                    Span::styled(
                        format!("retrying {}", count_text(snap.retrying)),
                        retry_style,
                    ),
                    Span::styled(
                        if s.prompts.is_empty() {
                            String::new()
                        } else {
                            format!("  waiting for you {}", s.prompts.len())
                        },
                        Style::new().fg(WARN),
                    ),
                ]),
            ],
        )
    } else {
        let text = match (&s.running, s.finished) {
            (_, Some(_)) => "Finished. Press q or Enter to exit.".to_owned(),
            (Some(Job::Plan), _) => "Counting what each phase needs...".to_owned(),
            (Some(Job::Phase(i)), _) => format!("Starting {}...", s.phases[*i].name),
            (None, _) => "Waiting...".to_owned(),
        };
        (" Phase ".to_owned(), vec![Line::raw(format!(" {text}"))])
    };
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title)),
        phase,
    );

    // The event log: warnings and retries land here, not on the terminal.
    let height = log.height.saturating_sub(2) as usize;
    let end = s.log.len().saturating_sub(s.log_scroll);
    let start = end.saturating_sub(height);
    let lines: Vec<Line> = s
        .log
        .iter()
        .skip(start)
        .take(end - start)
        .map(|l| {
            Line::from(vec![
                Span::styled(format!(" {} ", l.at), Style::new().fg(DIM)),
                Span::styled(
                    l.text.clone(),
                    if l.warn {
                        Style::new().fg(WARN)
                    } else {
                        Style::new()
                    },
                ),
            ])
        })
        .collect();
    let title = if s.log_scroll > 0 {
        format!(" Log (scrolled up {}; End follows) ", s.log_scroll)
    } else {
        " Log ".to_owned()
    };
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title)),
        log,
    );
}

fn draw_footer(frame: &mut Frame, area: Rect, s: &State) {
    let keys: &[(&str, &str)] = match s.screen {
        Screen::Picker => &[
            ("↑↓", "move"),
            ("space", "toggle"),
            ("a", "all"),
            ("enter", "download"),
            ("q", "cancel"),
        ],
        Screen::Settings if s.editing.is_some() => {
            &[("type", "value"), ("enter", "apply"), ("esc", "cancel")]
        }
        Screen::Settings => &[
            ("↑↓", "select"),
            ("←→", "change"),
            ("enter", "edit"),
            ("R", "restart run"),
            ("esc", "back"),
        ],
        Screen::Main if s.finished.is_some() => &[("q/enter", "exit"), ("↑↓", "scroll log")],
        Screen::Main if !s.asks.is_empty() => {
            &[("↑↓", "choose"), ("enter", "answer"), ("ctrl-c", "stop")]
        }
        Screen::Main if s.prompts.len() > 1 => &[
            ("1-6/↑↓", "choose"),
            ("enter", "decide"),
            ("a", "all waiting"),
            ("s", "settings"),
            ("ctrl-c", "stop"),
        ],
        Screen::Main if !s.prompts.is_empty() => &[
            ("1-6/↑↓", "choose"),
            ("enter", "decide"),
            ("s", "settings"),
            ("ctrl-c", "stop"),
        ],
        Screen::Main => &[
            ("q", "stop"),
            ("s", "settings"),
            ("↑↓ pgup/pgdn", "log"),
            ("end", "follow"),
            ("?", "help"),
        ],
    };
    let mut spans = Vec::new();
    for (k, what) in keys {
        spans.push(Span::styled(
            format!(" {k} "),
            Style::new().fg(Color::Black).bg(DIM),
        ));
        spans.push(Span::raw(format!(" {what} ")));
    }
    if s.stop_requested && s.finished.is_none() {
        spans.push(Span::styled(
            " stopping... ",
            Style::new().fg(WARN).add_modifier(Modifier::BOLD),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn popup_area(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn draw_popup(frame: &mut Frame, area: Rect, title: &str, lines: Vec<Line<'static>>, color: Color) {
    draw_popup_at(frame, area, title, lines, color, false);
}

fn draw_popup_at(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    lines: Vec<Line<'static>>,
    color: Color,
    bottom: bool,
) {
    let mut rect = popup_area(
        area,
        78.min(area.width.saturating_sub(2)).max(20),
        lines.len() as u16 + 2,
    );
    if bottom {
        rect.y = area.y + area.height - rect.height;
    }
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::bordered()
                .title(title.to_owned())
                .border_style(Style::new().fg(color).add_modifier(Modifier::BOLD)),
        ),
        rect,
    );
}

fn option_line(selected: bool, number: Option<usize>, text: &str) -> Line<'static> {
    let marker = if selected { "▶ " } else { "  " };
    let number = number.map(|n| format!("{n} ")).unwrap_or_default();
    let style = if selected {
        Style::new().fg(Color::Black).bg(ACCENT)
    } else {
        Style::new()
    };
    Line::styled(format!(" {marker}{number}{text}"), style)
}

fn draw_prompt(frame: &mut Frame, area: Rect, s: &State) {
    let Some(prompt) = s.prompts.front() else {
        return;
    };
    let f = &prompt.failure;
    let waiting = if s.prompts.len() > 1 {
        format!(" (1 of {})", s.prompts.len())
    } else {
        String::new()
    };
    let total = u64::from(f.attempts) * u64::from(f.round.max(1));
    let mut lines = vec![
        Line::from(vec![
            Span::styled(" Reason: ", Style::new().fg(DIM)),
            Span::styled(f.reason.clone(), Style::new().fg(BAD)),
        ]),
        Line::raw(format!(
            " Failed {} attempts{}. Other work continues; this {} waits.",
            f.attempts,
            if f.round > 1 {
                format!(" {} times ({total} in all)", f.round)
            } else {
                String::new()
            },
            f.item.split(' ').next().unwrap_or("item")
        )),
        Line::raw(""),
    ];
    match prompt.route_cursor {
        Some(at) => {
            lines.push(Line::styled(
                " Send the run's downloads through:",
                Style::new().add_modifier(Modifier::BOLD),
            ));
            // A window around the cursor keeps long interface lists on screen.
            const ROWS: usize = 7;
            let routes = s.route_choices();
            let first = at
                .saturating_sub(ROWS - 1)
                .min(routes.len().saturating_sub(ROWS));
            for (i, (_, label)) in routes.iter().enumerate().skip(first).take(ROWS) {
                lines.push(option_line(i == at, None, label));
            }
            if routes.len() > ROWS {
                lines.push(Line::styled(
                    format!(" ({} of {}; ↑↓ for more)", at + 1, routes.len()),
                    Style::new().fg(DIM),
                ));
            }
            lines.push(Line::styled(
                " enter: switch and retry now · esc: back",
                Style::new().fg(DIM),
            ));
        }
        None => {
            for (i, option) in PROMPT_OPTIONS.iter().enumerate() {
                let text = if i == 4 {
                    format!("{option} ({})", f.similar_key())
                } else {
                    (*option).to_owned()
                };
                lines.push(option_line(i == prompt.cursor, Some(i + 1), &text));
            }
            if s.prompts.len() > 1 {
                let mark = if s.prompt_all { "[x]" } else { "[ ]" };
                lines.push(Line::styled(
                    format!(
                        " {mark} a: give the same answer to all {} waiting",
                        s.prompts.len()
                    ),
                    Style::new().fg(if s.prompt_all { WARN } else { DIM }),
                ));
            }
        }
    }
    // At the bottom: the overall progress stays in view above it.
    draw_popup_at(
        frame,
        area,
        &format!(" {} {} needs a decision{waiting} ", f.phase, f.item),
        lines,
        WARN,
        true,
    );
}

fn draw_ask(frame: &mut Frame, area: Rect, ask: &state::Ask, waiting: usize) {
    let mut lines = vec![Line::raw(format!(" {}", ask.ask.text)), Line::raw("")];
    for (i, option) in ask.ask.options.iter().enumerate() {
        lines.push(option_line(i == ask.cursor, Some(i + 1), option));
    }
    let more = if waiting > 1 {
        format!(" (1 of {waiting})")
    } else {
        String::new()
    };
    // Wrapped text needs more rows than lines.len(); give the popup room.
    let rect_lines = lines.len() + ask.ask.text.len() / 70;
    let mut padded = lines;
    padded.extend(std::iter::repeat_n(
        Line::raw(""),
        rect_lines.saturating_sub(padded.len()),
    ));
    draw_popup(
        frame,
        area,
        &format!(" {}{more} ", ask.ask.title),
        padded,
        ACCENT,
    );
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let rows = [
        (
            "q",
            "stop cleanly (asks first): in-flight work commits, run again to resume",
        ),
        (
            "ctrl-c",
            "stop cleanly at once; press again to quit immediately",
        ),
        (
            "s",
            "settings: concurrency, bandwidth, interface, regions, layers...",
        ),
        (
            "↑↓ pgup pgdn",
            "scroll the log; home oldest, end newest (follow)",
        ),
        (
            "1-6 / enter",
            "answer a failure prompt (retry, later, interface, skip...)",
        ),
        ("?", "this help (any key closes it)"),
    ];
    let lines = rows
        .iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!(" {k:<13}"), Style::new().fg(ACCENT)),
                Span::raw(*v),
            ])
        })
        .collect();
    draw_popup(frame, area, " Keys ", lines, ACCENT);
}

fn draw_settings(frame: &mut Frame, area: Rect, s: &State) {
    let [list, detail] = Layout::vertical([Constraint::Min(3), Constraint::Length(5)]).areas(area);
    let height = list.height.saturating_sub(2) as usize;
    let first = s.settings_cursor.saturating_sub(height.saturating_sub(1));
    let lines: Vec<Line> = DEFS
        .iter()
        .enumerate()
        .skip(first)
        .take(height)
        .map(|(i, def)| {
            let selected = i == s.settings_cursor;
            let value = match (&s.editing, selected) {
                (Some(text), true) => format!("{text}▏"),
                _ => s.settings.values[i].display(),
            };
            let value = if value.is_empty() {
                "(default)".to_owned()
            } else {
                value
            };
            let kind = match def.kind {
                Kind::Bool => "◀▶",
                Kind::Choice(_) => "◀▶",
                Kind::Number { .. } => "◀▶ ⏎",
                Kind::Text => "⏎",
            };
            let style = if selected {
                Style::new().fg(Color::Black).bg(ACCENT)
            } else {
                Style::new()
            };
            Line::from(vec![
                Span::styled(format!(" {:<27}", def.label), style),
                Span::styled(format!(" {value:<18}"), style.add_modifier(Modifier::BOLD)),
                Span::styled(format!(" {kind:<5}"), Style::new().fg(DIM)),
                Span::styled(
                    format!(" [{}]", def.scope.tag()),
                    Style::new().fg(match def.scope {
                        super::settings::Scope::Live => GOOD,
                        super::settings::Scope::NextPhase => DIM,
                        super::settings::Scope::Restart => WARN,
                    }),
                ),
            ])
        })
        .collect();
    let title = if s.settings.restart_pending {
        " Settings (restart pending: R restarts the run) "
    } else {
        " Settings "
    };
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(title)
                .border_style(Style::new().fg(ACCENT)),
        ),
        list,
    );
    let def = &DEFS[s.settings_cursor];
    let mut lines = vec![Line::raw(format!(" {}", def.help))];
    if !s.message.is_empty() {
        lines.push(Line::styled(
            format!(" {}", s.message),
            Style::new().fg(WARN),
        ));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(format!(" {} ", def.label))),
        detail,
    );
}

fn draw_picker(frame: &mut Frame, area: Rect, s: &State) {
    let mut lines = vec![
        Line::raw(" Pick the high-detail regions (zoom 9-17); other coverage is unchanged."),
        Line::raw(""),
    ];
    for (i, item) in s.picker.iter().enumerate() {
        let mark = if item.chosen { "[x]" } else { "[ ]" };
        let (low, high) = mb_range(item.tiles);
        let style = if i == s.picker_cursor {
            Style::new().fg(Color::Black).bg(ACCENT)
        } else {
            Style::new()
        };
        lines.push(Line::styled(
            format!(
                " {mark} {:<40} {:>8} tiles  ~{low}-{high} MB",
                item.label,
                count_text(item.tiles)
            ),
            style,
        ));
    }
    let chosen: Vec<_> = s.picker.iter().filter(|i| i.chosen).collect();
    lines.push(Line::raw(""));
    lines.push(Line::raw(if chosen.is_empty() {
        " Total: nothing selected".to_owned()
    } else {
        let tiles: u64 = chosen.iter().map(|i| i.tiles).sum();
        let (low, high) = mb_range(tiles);
        format!(
            " Total: {} tiles, ~{low}-{high} MB of imagery",
            count_text(tiles)
        )
    }));
    if !s.message.is_empty() {
        lines.push(Line::styled(
            format!(" {}", s.message),
            Style::new().fg(WARN),
        ));
    }
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(" High-detail map regions ")
                .border_style(Style::new().fg(ACCENT)),
        ),
        area,
    );
}

/// Rough imagery size: zoom 9-17 satellite JPEG tiles at 25-40 KB each.
pub(crate) fn mb_range(tiles: u64) -> (u64, u64) {
    (tiles * 25 / 1000, tiles * 40 / 1000)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::session::protocol::{Event, FailureEvent, LevelSnap};
    use crate::session::settings::Settings;
    use crate::session::state::PickItem;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::collections::BTreeMap;

    /// The frame as plain text, one line per row (trailing spaces trimmed).
    pub(crate) fn render(s: &State, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, s)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_owned())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A run part way through buildings, as on the station.
    pub(crate) fn sample() -> State {
        let mut env = BTreeMap::new();
        env.insert("MAP_DIRECT_INTERFACE".to_owned(), "eth1".to_owned());
        env.insert("MAP_REGIONS".to_owned(), "urrg,ub".to_owned());
        let mut s = State::new(
            Settings::from_env(&env),
            "backend/data/maps/north_america".into(),
        );
        s.interfaces = vec!["eth0".into(), "eth1".into(), "wlan0".into()];
        s.default_interface = Some("eth1".into());
        s.clock = "01:12:09".into();
        s.start();
        s.on_plan(&serde_json::json!({
            "imagery": {"planned": 1_204_311, "pending": 52_000},
            "terrain": {"planned": 45_120, "pending": 3_000},
            "buildings": {"planned": 320, "pending": 120},
        }));
        s.on_exit(Some(0));
        let imagery = ProgressSnap {
            phase: "imagery".into(),
            unit: "tiles".into(),
            levels: vec![LevelSnap {
                label: "z17".into(),
                planned: 1_204_311,
                pending: 52_000,
                fetched: 52_000,
            }],
            elapsed_s: 2600.0,
            downloaded: 1_500 * 1024 * 1024,
            written: 1_500 * 1024 * 1024,
            ..ProgressSnap::default()
        };
        s.on_event(Event::Progress(imagery));
        s.on_exit(Some(0));
        let terrain = ProgressSnap {
            phase: "terrain".into(),
            levels: vec![LevelSnap {
                label: "z12".into(),
                planned: 45_120,
                pending: 3_000,
                fetched: 3_000,
            }],
            elapsed_s: 150.0,
            ..ProgressSnap::default()
        };
        s.on_event(Event::Progress(ProgressSnap {
            unit: "tiles".into(),
            ..terrain
        }));
        s.on_exit(Some(0));
        s.on_event(Event::Progress(ProgressSnap {
            phase: "buildings".into(),
            unit: "chunks".into(),
            levels: vec![LevelSnap {
                label: "z12".into(),
                planned: 320,
                pending: 120,
                fetched: 41,
            }],
            current: 0,
            failed: 0,
            retrying: 1,
            downloaded: 210 * 1024 * 1024,
            written: 96 * 1024 * 1024,
            elapsed_s: 905.0,
            route: "direct via eth1".into(),
            source: "lz4.overpass-api.de".into(),
            disk_free: Some(52 * 1024 * 1024 * 1024),
            reserve: 2048 * 1024 * 1024,
        }));
        for line in [
            "Buildings chunk 12/1150/1504: 1843 building(s) in 9 tile(s); 80 chunk(s) left",
            "Buildings chunk 12/1150/1505: HTTP 502 Bad Gateway; retrying in 30 s",
            "Buildings chunk 12/1150/1505: HTTP 502 Bad Gateway; retrying in 60 s",
        ] {
            s.on_line(line);
        }
        s
    }

    pub(crate) fn with_prompt(mut s: State) -> State {
        s.on_event(Event::Failure(FailureEvent {
            id: 7,
            phase: "buildings".into(),
            item: "chunk 12/1150/1505".into(),
            reason: "HTTP 502 Bad Gateway".into(),
            attempts: 8,
            round: 1,
            category: "HTTP 502".into(),
        }));
        s
    }

    #[test]
    fn the_main_screen_shows_every_phase_and_an_honest_overall_eta() {
        let text = render(&sample(), 100, 30);
        assert!(
            text.contains("GroundStation map download · groundstation · regions urrg,ub"),
            "{text}"
        );
        assert!(text.contains("route direct via eth1"), "{text}");
        assert!(
            text.contains("Phase 3/3: buildings · z12 · from lz4.overpass-api.de"),
            "{text}"
        );
        assert!(
            text.contains("disk 52.0 GiB free (reserve 2.0 GiB)"),
            "{text}"
        );
        assert!(
            text.contains("✓ imagery     1,204,311/1,204,311   tiles  done"),
            "{text}"
        );
        // 79 chunks left at the phase's own 22.07 s per chunk (905 s / 41): half an hour.
        assert!(
            text.contains("▶ buildings         241/320         chunks ETA 0h29m04s"),
            "{text}"
        );
        assert!(text.contains("2.7 chunks/min"), "{text}");
        assert!(text.contains("Phase 3/3: buildings · z12"), "{text}");
        assert!(text.contains("retrying 1"), "{text}");
        assert!(
            text.contains("HTTP 502 Bad Gateway; retrying in 60 s"),
            "{text}"
        );
        assert!(text.contains(" q  stop "), "{text}");
    }

    #[test]
    fn an_80_by_24_terminal_keeps_every_panel() {
        let text = render(&with_prompt(sample()), 80, 24);
        assert_eq!(text.lines().count(), 24);
        assert!(text.lines().all(|l| l.chars().count() <= 80));
        assert!(text.contains("Overall"), "{text}");
        assert!(
            text.contains("buildings chunk 12/1150/1505 needs a decision"),
            "{text}"
        );
        assert!(text.contains("1 Retry now"), "{text}");
        assert!(
            text.contains("6 Quit (clean stop, everything committed)"),
            "{text}"
        );
        assert!(text.contains("1-6/↑↓"), "{text}");
        // Tiny terminals do not panic.
        render(&sample(), 20, 6);
        render(&sample(), 1, 1);
    }

    #[test]
    fn the_interface_list_and_settings_screen_render() {
        let mut s = with_prompt(sample());
        s.on_key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Char('3'),
        ));
        let text = render(&s, 80, 24);
        assert!(
            text.contains("normal route (no interface binding)"),
            "{text}"
        );
        assert!(
            text.contains("auto (default-route interface, now eth1)"),
            "{text}"
        );
        assert!(text.contains("wlan0"), "{text}");
        // Long interface lists scroll inside the popup.
        let mut s = with_prompt(sample());
        s.interfaces = (0..12).map(|i| format!("eth{i}")).collect();
        s.on_key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Char('3'),
        ));
        for _ in 0..13 {
            s.on_key(ratatui::crossterm::event::KeyEvent::from(
                ratatui::crossterm::event::KeyCode::Down,
            ));
        }
        let text = render(&s, 80, 24);
        assert!(text.contains("▶ eth11"), "{text}");
        assert!(text.contains("(14 of 14; ↑↓ for more)"), "{text}");
        let mut s = sample();
        s.screen = Screen::Settings;
        s.settings_cursor = Settings::index("bandwidth");
        let text = render(&s, 80, 24);
        assert!(text.contains("Concurrency"), "{text}");
        assert!(text.contains("[live]"), "{text}");
        assert!(text.contains("(MAP_MAX_BANDWIDTH_MIBPS)"), "{text}");
        // The list scrolls to the selected setting (the last one here).
        s.settings_cursor = Settings::index("profile");
        let text = render(&s, 80, 24);
        assert!(text.contains("[restart]"), "{text}");
        assert!(text.contains("Overpass hosts"), "{text}");
    }

    /// `MAP_TUI_FRAMES=DIR cargo test -p map_downloader frames` writes the
    /// documentation's text captures.
    #[test]
    fn frames() {
        let Some(dir) = std::env::var_os("MAP_TUI_FRAMES") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = sample();
        settings.screen = Screen::Settings;
        settings.settings_cursor = Settings::index("interface");
        let mut route = with_prompt(sample());
        route.on_key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Char('3'),
        ));
        let picker = State::new(
            Settings::from_env(&BTreeMap::new()),
            "backend/data/maps/north_america".into(),
        )
        .with_picker(crate::session::pick_items("urrg"));
        for (name, s, w, h) in [
            ("main-100x30", sample(), 100, 30),
            ("main-80x24", sample(), 80, 24),
            ("prompt-80x24", with_prompt(sample()), 80, 24),
            ("prompt-interface-80x24", route, 80, 24),
            ("settings-80x24", settings, 80, 24),
            ("picker-80x24", picker, 80, 24),
        ] {
            std::fs::write(dir.join(format!("{name}.txt")), render(&s, w, h) + "\n").unwrap();
        }
    }

    #[test]
    fn the_picker_and_planning_render() {
        let s = State::new(Settings::from_env(&BTreeMap::new()), "x".into()).with_picker(vec![
            PickItem {
                name: "urrg".into(),
                label: "URRG launch field (Potter, NY)".into(),
                tiles: 12_474,
                chosen: true,
            },
            PickItem {
                name: "ub".into(),
                label: "UB campus (Buffalo, NY)".into(),
                tiles: 7_246,
                chosen: false,
            },
        ]);
        let text = render(&s, 80, 24);
        assert!(
            text.contains("[x] URRG launch field (Potter, NY)"),
            "{text}"
        );
        assert!(text.contains("Total: 12,474 tiles, ~311-498 MB"), "{text}");
        let mut s = State::new(Settings::from_env(&BTreeMap::new()), "x".into());
        s.start();
        s.on_event(Event::Scan(crate::session::protocol::ScanSnap {
            checked: 500,
            total: 1000,
            elapsed_s: 2.0,
            layers: vec![("imagery".into(), 300, 800)],
        }));
        let text = render(&s, 80, 24);
        assert!(text.contains("Planning: scanning saved map data"), "{text}");
        assert!(text.contains("500/1,000  50.0%"), "{text}");
    }
}
