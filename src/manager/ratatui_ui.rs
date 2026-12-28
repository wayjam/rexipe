use crate::commands::RuntimePaths;
use crate::manager::inspection::{load_update_check, save_update_check};
use crate::manager::jobs::JobDispatcher;
use crate::manager::state::{Effect, JobEvent, ManagerState, Viewport};
use crate::manager::view::{EmptyState, KeyHint, LogLine, Node, SplitFocus, TableRow, Tone};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{execute, queue};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::io::{self, Stdout};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorProfile {
    NoColor,
    Ansi16,
    TrueColor,
}

impl ColorProfile {
    fn detect() -> Self {
        if std::env::var_os("NO_COLOR").is_some() {
            return Self::NoColor;
        }
        if let Ok(term) = std::env::var("TERM") {
            if term == "dumb" {
                return Self::NoColor;
            }
        }
        if let Ok(ct) = std::env::var("COLORTERM") {
            let ct = ct.to_ascii_lowercase();
            if ct.contains("truecolor") || ct.contains("24bit") {
                return Self::TrueColor;
            }
        }
        Self::Ansi16
    }

    fn style(self, tone: Tone) -> Style {
        match self {
            Self::NoColor => match tone {
                Tone::Strong => Style::default().add_modifier(Modifier::BOLD),
                Tone::Muted => Style::default().add_modifier(Modifier::DIM),
                Tone::Accent => Style::default().add_modifier(Modifier::UNDERLINED),
                Tone::Danger => Style::default().add_modifier(Modifier::BOLD),
                _ => Style::default(),
            },
            Self::Ansi16 => match tone {
                Tone::Default => Style::default(),
                Tone::Accent => Style::default().fg(Color::Cyan),
                Tone::Muted => Style::default().fg(Color::DarkGray),
                Tone::Ok => Style::default().fg(Color::Green),
                Tone::Warn => Style::default().fg(Color::Yellow),
                Tone::Danger => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                Tone::Strong => Style::default().add_modifier(Modifier::BOLD),
            },
            Self::TrueColor => match tone {
                Tone::Default => Style::default(),
                Tone::Accent => Style::default().fg(Color::Rgb(110, 198, 255)),
                Tone::Muted => Style::default().fg(Color::Rgb(140, 148, 162)),
                Tone::Ok => Style::default().fg(Color::Rgb(118, 214, 138)),
                Tone::Warn => Style::default().fg(Color::Rgb(245, 198, 92)),
                Tone::Danger => Style::default()
                    .fg(Color::Rgb(244, 114, 114))
                    .add_modifier(Modifier::BOLD),
                Tone::Strong => Style::default().add_modifier(Modifier::BOLD),
            },
        }
    }

    fn selected_style(self) -> Style {
        match self {
            Self::NoColor => Style::default().add_modifier(Modifier::REVERSED),
            Self::Ansi16 => Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
            Self::TrueColor => Style::default()
                .bg(Color::Rgb(42, 62, 92))
                .fg(Color::Rgb(240, 246, 255))
                .add_modifier(Modifier::BOLD),
        }
    }
}

struct TerminalGuard;

#[derive(Default)]
struct TableHit {
    area: Rect,
    ids: Vec<String>,
}

impl TableHit {
    fn plugin_at(&self, column: u16, row: u16) -> Option<&str> {
        if column < self.area.x
            || column >= self.area.right()
            || row < self.area.y
            || row >= self.area.bottom()
        {
            return None;
        }
        self.ids
            .get(usize::from(row - self.area.y))
            .map(String::as_str)
    }
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            EndSynchronizedUpdate,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
    }
}

fn close_rex_fallback_terminal_if_needed() {
    let Ok(rex_bin) = std::env::var("REXIPE_FALLBACK_REX") else {
        return;
    };
    let Ok(block_id) = std::env::var("REX_BLOCK") else {
        return;
    };
    if rex_bin.trim().is_empty() || block_id.trim().is_empty() {
        return;
    }
    let _ = Command::new(rex_bin)
        .args([
            "--autostart=false",
            "block",
            "close",
            "-s",
            &block_id,
            &block_id,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn run_terminal(paths: &RuntimePaths) -> io::Result<()> {
    let guard = TerminalGuard::enter()?;
    let profile = ColorProfile::detect();
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let (job_tx, job_rx) = mpsc::sync_channel::<JobEvent>(128);
    let dispatcher = JobDispatcher::new(paths.clone(), job_tx);
    let mut state = ManagerState::new(paths.config_readonly(), paths.lockfile_readonly());
    if let Some(record) = load_update_check(&paths.data_dir) {
        state.set_last_update_check(record);
    }

    let size = terminal.size()?;
    let init_effects = state.init(
        Viewport {
            width: size.width,
            height: size.height,
        },
        None,
    );
    apply_effects(init_effects, &dispatcher, &paths.data_dir);

    let mut hit = TableHit::default();
    let mut running = true;

    while running {
        for job_ev in job_rx.try_iter().take(64) {
            let effects = state.on_job_event(job_ev);
            if apply_effects(effects, &dispatcher, &paths.data_dir) {
                running = false;
            }
        }
        if !running {
            break;
        }

        let size = terminal.size()?;
        state.resize(size.width, size.height);
        if state.dirty {
            let view = state.render_view();
            state.dirty = false;
            hit = TableHit::default();
            draw_synchronized(&mut terminal, &view, profile, &mut hit)?;
        }

        // Poll terminal input with a short timeout so background job events render promptly.
        if event::poll(Duration::from_millis(25))? {
            let ev = event::read()?;
            let effects = match ev {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let Some((name, text)) = map_key_event(key) {
                        let current = terminal.size()?;
                        let resized = current.width != state.viewport.width
                            || current.height != state.viewport.height;
                        if resized {
                            state.resize(current.width, current.height);
                        }
                        if resized && name == "y" {
                            Vec::new()
                        } else {
                            state.handle_key(&name, text.as_deref())
                        }
                    } else {
                        Vec::new()
                    }
                }
                Event::Paste(pasted) => state.handle_key("", Some(&pasted)),
                Event::Resize(w, h) => {
                    state.resize(w, h);
                    Vec::new()
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollUp => state.handle_scroll(-3),
                    MouseEventKind::ScrollDown => state.handle_scroll(3),
                    MouseEventKind::Down(MouseButton::Left) => hit
                        .plugin_at(mouse.column, mouse.row)
                        .map_or_else(Vec::new, |id| state.handle_click_row(id)),
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            if apply_effects(effects, &dispatcher, &paths.data_dir) {
                running = false;
            }
        }
    }

    drop(guard);
    close_rex_fallback_terminal_if_needed();
    Ok(())
}

fn apply_effects(
    effects: Vec<Effect>,
    dispatcher: &JobDispatcher,
    data_dir: &std::path::Path,
) -> bool {
    let mut should_close = false;
    for effect in effects {
        match effect {
            Effect::StartQuery(id, req) => dispatcher.start_query(id, req),
            Effect::ReadRuntime(id) => dispatcher.read_runtime(id),
            Effect::StartWrite(id, req) => dispatcher.start_write(id, req),
            Effect::CancelQuery(id) => dispatcher.cancel_query(id),
            Effect::PersistState(_) => {}
            Effect::PersistUpdateCheck(record) => {
                let _ = save_update_check(data_dir, &record);
            }
            Effect::Close => should_close = true,
        }
    }
    should_close
}

fn draw_synchronized(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    view: &Node,
    profile: ColorProfile,
    hit: &mut TableHit,
) -> io::Result<()> {
    queue!(io::stdout(), BeginSynchronizedUpdate)?;
    let draw_res = terminal.draw(|frame| {
        let area = frame.area();
        if area.width < 20 || area.height < 6 {
            frame.render_widget(Paragraph::new("q Close   Resize"), area);
        } else {
            render_node(frame, area, view, profile, hit);
        }
    });
    execute!(io::stdout(), EndSynchronizedUpdate)?;
    draw_res.map(|_| ())
}

fn render_node(
    frame: &mut Frame<'_>,
    area: Rect,
    node: &Node,
    profile: ColorProfile,
    hit: &mut TableHit,
) {
    match node {
        Node::Page {
            title,
            status,
            status_tone,
            readonly_badge,
            action_bar,
            body,
            footer,
            hints,
        } => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Length(u16::from(action_bar.is_some())),
                    Constraint::Min(3),
                    Constraint::Length(2),
                ])
                .split(area);

            render_header(
                frame,
                chunks[0],
                title,
                status,
                *status_tone,
                readonly_badge.as_deref(),
                profile,
            );
            if let Some(actions) = action_bar {
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        format!(" {actions}"),
                        profile.style(Tone::Accent),
                    )),
                    chunks[1],
                );
            }
            render_node(frame, chunks[2], body, profile, hit);
            render_footer(frame, chunks[3], footer, hints, profile);
        }
        Node::Split {
            left_width,
            focus,
            left,
            right,
        } => {
            let columns = Layout::horizontal([
                Constraint::Length(*left_width),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);
            render_node(frame, columns[0], left, profile, hit);
            let tone = if *focus == SplitFocus::Right {
                Tone::Accent
            } else {
                Tone::Muted
            };
            let divider: Vec<Line<'_>> = (0..area.height)
                .map(|_| Line::styled("│", profile.style(tone)))
                .collect();
            frame.render_widget(Paragraph::new(divider), columns[1]);
            render_node(frame, columns[2], right, profile, &mut TableHit::default());
        }
        Node::Table {
            summary,
            headers,
            rows,
            empty,
        } => {
            render_table(
                frame,
                area,
                summary,
                headers,
                rows,
                empty.as_ref(),
                profile,
                hit,
            );
        }
        Node::KvList { title, lines, .. } => {
            render_lines(frame, area, title, lines, profile);
        }
        Node::LogView {
            title,
            follow,
            lines,
            position: _,
            paused_new,
            dropped,
        } => {
            render_log_view(
                frame,
                area,
                title,
                *follow,
                lines,
                *paused_new,
                *dropped,
                profile,
            );
        }
        Node::Prompt {
            title,
            label,
            value,
            placeholder,
            help,
        } => {
            render_prompt(frame, area, title, label, value, placeholder, help, profile);
        }
        Node::Confirm { title, lines } => {
            let heading = Line::styled(format!(" Confirm  {title}"), profile.style(Tone::Warn));
            let rows = std::iter::once(heading)
                .chain(lines.iter().map(|text| Line::from(format!(" {text}"))))
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(rows), area);
        }
    }
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    status: &str,
    status_tone: Tone,
    readonly_badge: Option<&str>,
    profile: ColorProfile,
) {
    let mut spans = vec![
        Span::styled(format!(" {title} "), profile.style(Tone::Strong)),
        Span::styled("· ", profile.style(Tone::Muted)),
        Span::styled(status, profile.style(status_tone)),
    ];
    if let Some(badge) = readonly_badge {
        spans.push(Span::styled(
            format!("  [{badge}]"),
            profile.style(Tone::Warn),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    footer: &str,
    hints: &[KeyHint],
    profile: ColorProfile,
) {
    let mut hint_spans = Vec::new();
    for (idx, hint) in hints.iter().enumerate() {
        if idx > 0 {
            hint_spans.push(Span::styled("  ", profile.style(Tone::Muted)));
        }
        hint_spans.push(Span::styled(hint.key.as_str(), profile.style(Tone::Accent)));
        hint_spans.push(Span::styled(
            format!(" {}", hint.label),
            profile.style(Tone::Muted),
        ));
    }
    let lines = vec![
        Line::from(Span::styled(
            format!(" {footer}"),
            profile.style(Tone::Muted),
        )),
        Line::from(hint_spans),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

#[allow(clippy::too_many_arguments)]
fn render_table(
    frame: &mut Frame<'_>,
    area: Rect,
    summary: &str,
    headers: &str,
    rows: &[TableRow],
    empty: Option<&EmptyState>,
    profile: ColorProfile,
    hit: &mut TableHit,
) {
    let mut lines = vec![Line::styled(
        format!(" {summary}"),
        profile.style(Tone::Accent),
    )];
    if let Some(empty) = empty {
        lines.push(Line::from(""));
        lines.push(Line::styled(
            format!(" {}", empty.title),
            profile.style(Tone::Strong),
        ));
        lines.push(Line::styled(
            format!(" {}", empty.detail),
            profile.style(Tone::Muted),
        ));
    } else {
        lines.push(Line::styled(headers, profile.style(Tone::Muted)));
        hit.area = Rect::new(area.x, area.y + 2, area.width, rows.len() as u16);
        hit.ids = rows.iter().map(|row| row.id.clone()).collect();
        for row in rows {
            let style = |tone| {
                if row.selected {
                    profile.selected_style()
                } else {
                    profile.style(tone)
                }
            };
            let prefix = match (row.selected, row.marked) {
                (true, true) => "> [x] ",
                (true, false) => ">     ",
                (false, true) => "  [x] ",
                (false, false) => "      ",
            };
            let mut spans = vec![Span::styled(prefix, style(Tone::Default))];
            for (index, cell) in row.cells.iter().enumerate() {
                if index > 0 {
                    spans.push(Span::styled(" ", style(Tone::Default)));
                }
                spans.push(Span::styled(cell.text.as_str(), style(cell.tone)));
            }
            lines.push(Line::from(spans));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_lines(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    lines: &[LogLine],
    profile: ColorProfile,
) {
    let heading = Line::styled(format!(" {title}"), profile.style(Tone::Strong));
    let mut out = vec![heading];
    for row in lines {
        let spans = std::iter::once(Span::raw(" "))
            .chain(
                row.spans
                    .iter()
                    .map(|sp| Span::styled(sp.text.as_str(), profile.style(sp.tone))),
            )
            .collect::<Vec<_>>();
        out.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(out), area);
}

#[allow(clippy::too_many_arguments)]
fn render_log_view(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    follow: bool,
    lines: &[LogLine],
    paused_new: usize,
    dropped: usize,
    profile: ColorProfile,
) {
    let mode_tag = if follow {
        "Follow".to_string()
    } else if paused_new > 0 {
        format!("Paused · {paused_new} new")
    } else {
        "Paused".to_string()
    };
    let header_title = if dropped > 0 {
        format!(" {title} · {mode_tag} · {dropped} dropped ")
    } else {
        format!(" {title} · {mode_tag} ")
    };
    render_lines(frame, area, header_title.trim(), lines, profile);
}

#[allow(clippy::too_many_arguments)]
fn render_prompt(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    label: &str,
    value: &str,
    placeholder: &str,
    help: &str,
    profile: ColorProfile,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(profile.style(Tone::Accent))
        .title(Span::styled(
            format!(" {title} "),
            profile.style(Tone::Strong),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let input_span = if value.is_empty() {
        Span::styled(placeholder, profile.style(Tone::Muted))
    } else {
        Span::styled(format!("{value}▌"), profile.style(Tone::Strong))
    };
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(format!(" {label}: "), profile.style(Tone::Accent)),
            input_span,
        ]),
        Line::from(""),
        Line::from(Span::styled(format!(" {help}"), profile.style(Tone::Muted))),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn map_key_event(key: KeyEvent) -> Option<(String, Option<String>)> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('c') if ctrl => Some(("ctrl+c".into(), None)),
        KeyCode::Char('d') if ctrl => Some(("ctrl+d".into(), None)),
        KeyCode::Char('u') if ctrl => Some(("ctrl+u".into(), None)),
        KeyCode::Char(' ') => Some(("space".into(), Some(" ".into()))),
        KeyCode::Char(c) => {
            let s = c.to_string();
            Some((s.clone(), Some(s)))
        }
        KeyCode::Enter => Some(("enter".into(), None)),
        KeyCode::Esc => Some(("esc".into(), None)),
        KeyCode::Backspace => Some(("backspace".into(), None)),
        KeyCode::Up => Some(("up".into(), None)),
        KeyCode::Down => Some(("down".into(), None)),
        KeyCode::Left => Some(("left".into(), None)),
        KeyCode::Right => Some(("right".into(), None)),
        KeyCode::PageUp => Some(("pgup".into(), None)),
        KeyCode::PageDown => Some(("pgdn".into(), None)),
        KeyCode::Home => Some(("home".into(), None)),
        KeyCode::End => Some(("end".into(), None)),
        KeyCode::Tab => Some(("tab".into(), None)),
        _ => None,
    }
}
