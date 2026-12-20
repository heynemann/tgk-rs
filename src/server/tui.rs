use std::{
    io,
    time::{Duration, Instant},
};

use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
};

use super::{Shared, db::AuditRow, state::SETTINGS};
use crate::{
    proto::{EntryStatus, GroupStatus, Suggestion},
    util::{fmt_bytes, fmt_duration, fmt_elapsed, now_ms},
};

const ACTOR: &str = "tui";
const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;
const OK: Color = Color::Green;
const WARN: Color = Color::Yellow;
const BAD: Color = Color::Red;
const REFRESH: Duration = Duration::from_millis(500);
const FLASH_FOR: Duration = Duration::from_secs(4);
const TOAST_MAX_WIDTH: u16 = 64;

fn u16_len(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

struct View {
    groups: Vec<GroupStatus>,
    cpu: Option<f64>,
    mem: Option<f64>,
    swap: Option<u64>,
    ncpu: usize,
    total_mem: u64,
    suggestions: Vec<Suggestion>,
    audit: Vec<AuditRow>,
    toast: Option<String>,
    settings: Vec<(String, String)>,
}

fn snapshot(shared: &Shared) -> View {
    let s = shared.lock().unwrap();
    let last = s.sys.back();
    View {
        groups: s.status(None),
        cpu: last.map(|l| l.cpu),
        mem: last.map(|l| l.mem),
        swap: last.map(|l| l.swap),
        ncpu: s.ncpu,
        total_mem: s.total_mem,
        suggestions: s.suggestions.clone(),
        audit: s.audit.iter().take(100).cloned().collect(),
        toast: s.toast.as_ref().map(|(m, _)| m.clone()),
        settings: SETTINGS
            .iter()
            .map(|(k, _)| ((*k).to_string(), fmt_duration(s.setting(k))))
            .collect(),
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Focus {
    Groups,
    Entries,
}

enum Overlay {
    None,
    Help,
    History,
    Settings(usize),
    Input {
        title: String,
        key: String,
        buf: String,
        error: Option<String>,
    },
    Confirm {
        msg: String,
        action: Action,
    },
}

enum Action {
    Kick(String),
    Quit,
}

#[derive(PartialEq)]
enum Next {
    Stay,
    Quit,
}

struct App {
    focus: Focus,
    group: usize,
    entry: usize,
    suggestion: usize,
    overlay: Overlay,
    flash: Option<(String, Instant)>,
}

pub fn run(shared: &Shared) -> io::Result<()> {
    let mut term = ratatui::init();
    let mut app = App {
        focus: Focus::Groups,
        group: 0,
        entry: 0,
        suggestion: 0,
        overlay: Overlay::None,
        flash: None,
    };
    let result = (|| loop {
        let view = snapshot(shared);
        app.clamp(&view);
        term.draw(|f| draw(f, &app, &view))?;
        if !event::poll(REFRESH)? {
            continue;
        }
        if let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && app.on_key(key, shared, &view) == Next::Quit
        {
            return Ok(());
        }
    })();
    ratatui::restore();
    result
}

impl App {
    fn clamp(&mut self, view: &View) {
        self.group = self.group.min(view.groups.len().saturating_sub(1));
        let entries = view.groups.get(self.group).map_or(0, |g| g.entries.len());
        self.entry = self.entry.min(entries.saturating_sub(1));
        self.suggestion = self
            .suggestion
            .min(view.suggestions.len().saturating_sub(1));
        if self
            .flash
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() > FLASH_FOR)
        {
            self.flash = None;
        }
    }

    fn flash(&mut self, result: Result<String, String>) {
        let msg = result.unwrap_or_else(|e| format!("error: {e}"));
        self.flash = Some((msg, Instant::now()));
    }

    fn selected_group<'a>(&self, view: &'a View) -> Option<&'a GroupStatus> {
        view.groups.get(self.group)
    }

    fn selected_entry<'a>(&self, view: &'a View) -> Option<&'a EntryStatus> {
        self.selected_group(view)?.entries.get(self.entry)
    }

    fn on_key(&mut self, key: KeyEvent, shared: &Shared, view: &View) -> Next {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Next::Quit;
        }
        match std::mem::replace(&mut self.overlay, Overlay::None) {
            Overlay::None => return self.on_dashboard_key(key, shared, view),
            Overlay::Help | Overlay::History => {}
            Overlay::Settings(selected) => self.on_settings_key(key, selected, view),
            Overlay::Input {
                title,
                key: config_key,
                buf,
                error,
            } => self.on_input_key(key, shared, title, config_key, buf, error),
            Overlay::Confirm { msg, action } => {
                return self.on_confirm_key(key, shared, msg, action);
            }
        }
        Next::Stay
    }

    fn on_settings_key(&mut self, key: KeyEvent, selected: usize, view: &View) {
        let last = view.settings.len().saturating_sub(1);
        self.overlay = match key.code {
            KeyCode::Up | KeyCode::Char('k') => Overlay::Settings(selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => Overlay::Settings((selected + 1).min(last)),
            KeyCode::Enter => {
                let (config_key, value) = &view.settings[selected];
                Overlay::Input {
                    title: format!("{config_key} (e.g. 30s, 5m, 7d)"),
                    key: config_key.clone(),
                    buf: value.clone(),
                    error: None,
                }
            }
            KeyCode::Esc | KeyCode::Char('q' | 's') => Overlay::None,
            _ => Overlay::Settings(selected),
        };
    }

    fn on_input_key(
        &mut self,
        key: KeyEvent,
        shared: &Shared,
        title: String,
        config_key: String,
        mut buf: String,
        mut error: Option<String>,
    ) {
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => match shared.lock().unwrap().config_set(ACTOR, &config_key, &buf) {
                Ok(_) => return,
                Err(e) => error = Some(e),
            },
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(c) => {
                buf.push(c);
                error = None;
            }
            _ => {}
        }
        self.overlay = Overlay::Input {
            title,
            key: config_key,
            buf,
            error,
        };
    }

    fn on_confirm_key(
        &mut self,
        key: KeyEvent,
        shared: &Shared,
        msg: String,
        action: Action,
    ) -> Next {
        match key.code {
            KeyCode::Char('y' | 'Y') | KeyCode::Enter => match action {
                Action::Quit => return Next::Quit,
                Action::Kick(id) => {
                    let result = shared.lock().unwrap().kick(ACTOR, &id);
                    self.flash(result);
                }
            },
            KeyCode::Char('n' | 'N') | KeyCode::Esc => {}
            _ => self.overlay = Overlay::Confirm { msg, action },
        }
        Next::Stay
    }

    fn on_dashboard_key(&mut self, key: KeyEvent, shared: &Shared, view: &View) -> Next {
        match key.code {
            KeyCode::Char('q') => return self.ask_quit(view),
            KeyCode::Char('?') => self.overlay = Overlay::Help,
            KeyCode::Char('h') => self.overlay = Overlay::History,
            KeyCode::Char('s') => self.overlay = Overlay::Settings(0),
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => self.toggle_focus(),
            KeyCode::Up | KeyCode::Char('k') => self.select_previous(),
            KeyCode::Down | KeyCode::Char('j') => self.select_next(),
            KeyCode::Char('+' | '=') => self.adjust_max(shared, view, 1),
            KeyCode::Char('-') => self.adjust_max(shared, view, -1),
            KeyCode::Char('r') => self.edit_runtime(view),
            KeyCode::Char('x') => self.confirm_kick(view),
            KeyCode::Char('[') => self.move_selected(shared, view, -1),
            KeyCode::Char(']') => self.move_selected(shared, view, 1),
            KeyCode::Char('n') if !view.suggestions.is_empty() => {
                self.suggestion = (self.suggestion + 1) % view.suggestions.len();
            }
            KeyCode::Char('a') => self.accept_suggestion(shared, view),
            KeyCode::Char('d') => self.dismiss_suggestion(shared, view),
            _ => {}
        }
        Next::Stay
    }

    fn ask_quit(&mut self, view: &View) -> Next {
        let busy: usize = view.groups.iter().map(|g| g.running + g.waiting).sum();
        if busy == 0 {
            return Next::Quit;
        }
        self.overlay = Overlay::Confirm {
            msg: format!(
                "Quit with {busy} queued/running? Running commands keep going and waiting CLIs \
                 reconnect when the server is back."
            ),
            action: Action::Quit,
        };
        Next::Stay
    }

    fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Groups => Focus::Entries,
            Focus::Entries => Focus::Groups,
        };
    }

    fn select_previous(&mut self) {
        match self.focus {
            Focus::Groups => {
                self.group = self.group.saturating_sub(1);
                self.entry = 0;
            }
            Focus::Entries => self.entry = self.entry.saturating_sub(1),
        }
    }

    fn select_next(&mut self) {
        match self.focus {
            Focus::Groups => {
                self.group += 1;
                self.entry = 0;
            }
            Focus::Entries => self.entry += 1,
        }
    }

    fn adjust_max(&mut self, shared: &Shared, view: &View, delta: i64) {
        let Some(g) = self.selected_group(view) else {
            return;
        };
        let new = (i64::from(g.max) + delta).max(0);
        let key = format!("group.{}.max", g.name);
        if let Err(e) = shared
            .lock()
            .unwrap()
            .config_set(ACTOR, &key, &new.to_string())
        {
            self.flash(Err(e));
        }
    }

    fn edit_runtime(&mut self, view: &View) {
        let Some(g) = self.selected_group(view) else {
            return;
        };
        self.overlay = Overlay::Input {
            title: format!("{} max runtime (e.g. 30m, `none` to disable)", g.name),
            key: format!("group.{}.max_runtime", g.name),
            buf: g.max_runtime_ms.map_or_else(|| "none".into(), fmt_duration),
            error: None,
        };
    }

    fn confirm_kick(&mut self, view: &View) {
        let Some(e) = self.selected_entry(view) else {
            return;
        };
        let what = if e.running {
            "Stop running"
        } else {
            "Remove waiting"
        };
        self.overlay = Overlay::Confirm {
            msg: format!("{what} `{}`?", e.command),
            action: Action::Kick(e.id.clone()),
        };
    }

    fn move_selected(&mut self, shared: &Shared, view: &View, delta: isize) {
        let Some(e) = self.selected_entry(view) else {
            return;
        };
        let Some(position) = e.position else {
            self.flash(Err("only waiting entries can be moved".into()));
            return;
        };
        let to = position.saturating_add_signed(delta).max(1);
        let result = shared.lock().unwrap().move_entry(ACTOR, &e.id, to);
        match result {
            Ok(_) => self.entry = self.entry.saturating_add_signed(delta),
            Err(err) => self.flash(Err(err)),
        }
    }

    fn accept_suggestion(&mut self, shared: &Shared, view: &View) {
        let Some(s) = view.suggestions.get(self.suggestion) else {
            return;
        };
        let result = shared
            .lock()
            .unwrap()
            .accept_suggestion(ACTOR, s.id)
            .map(|(key, old, new)| format!("{key}: {old} → {new}"));
        self.flash(result);
    }

    fn dismiss_suggestion(&mut self, shared: &Shared, view: &View) {
        let Some(s) = view.suggestions.get(self.suggestion) else {
            return;
        };
        let result = shared.lock().unwrap().dismiss_suggestion(s.id);
        self.flash(result);
    }
}

fn panel(title: &str, focused: bool) -> Block<'_> {
    let block = Block::bordered().title(format!(" {title} "));
    if focused {
        block
            .border_style(Style::new().fg(ACCENT))
            .title_style(Style::new().fg(ACCENT).bold())
    } else {
        block.border_style(Style::new().fg(MUTED))
    }
}

fn or_dash(v: Option<u64>, f: fn(u64) -> String) -> String {
    v.map_or_else(|| "-".into(), f)
}

fn cpu_text(cpu: Option<f64>) -> String {
    cpu.map_or_else(|| "-".into(), |c| format!("{c:.0}%"))
}

fn load_color(pct: f64) -> Color {
    if pct < 60.0 {
        OK
    } else if pct < 85.0 {
        WARN
    } else {
        BAD
    }
}

fn draw(f: &mut Frame, app: &App, view: &View) {
    let [main, footer] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(f.area());
    let [left, right] =
        Layout::horizontal([Constraint::Min(60), Constraint::Length(36)]).areas(main);
    let groups_height = (u16_len(view.groups.len()) + 3).clamp(5, (left.height / 2).max(5));
    let [groups_area, entries_area] =
        Layout::vertical([Constraint::Length(groups_height), Constraint::Min(4)]).areas(left);
    let [system_area, suggestions_area] =
        Layout::vertical([Constraint::Length(7), Constraint::Min(4)]).areas(right);

    draw_groups(f, app, view, groups_area);
    draw_entries(f, app, view, entries_area);
    draw_system(f, view, system_area);
    draw_suggestions(f, app, view, suggestions_area);
    draw_footer(f, footer);
    draw_toast(f, app, view, main);
    draw_overlay(f, app, view);
}

fn draw_toast(f: &mut Frame, app: &App, view: &View, main: Rect) {
    let Some(msg) = app
        .flash
        .as_ref()
        .map(|(m, _)| m.as_str())
        .or(view.toast.as_deref())
    else {
        return;
    };
    let width = (u16_len(msg.chars().count()) + 4)
        .min(TOAST_MAX_WIDTH)
        .min(main.width.saturating_sub(2));
    let text_width = usize::from(width.saturating_sub(4)).max(1);
    let height = u16_len(msg.chars().count().div_ceil(text_width)) + 2;
    let area = Rect {
        x: main.right().saturating_sub(width + 1),
        y: main.bottom().saturating_sub(height),
        width,
        height,
    };
    let color = if msg.starts_with("error") {
        BAD
    } else {
        ACCENT
    };
    f.render_widget(Clear, area);
    let block = Block::bordered()
        .border_style(Style::new().fg(color))
        .padding(ratatui::widgets::Padding::horizontal(1));
    f.render_widget(
        Paragraph::new(msg).wrap(Wrap { trim: true }).block(block),
        area,
    );
}

fn header(cells: &[&'static str]) -> Row<'static> {
    Row::new(cells.to_vec()).style(Style::new().fg(MUTED).add_modifier(Modifier::BOLD))
}

fn count_cell(n: usize, active: Color) -> Cell<'static> {
    Cell::from(n.to_string()).fg(if n > 0 { active } else { MUTED })
}

fn draw_groups(f: &mut Frame, app: &App, view: &View, area: Rect) {
    let focused = app.focus == Focus::Groups;
    if view.groups.is_empty() {
        let hint = Paragraph::new(vec![
            Line::from("No groups yet.").fg(MUTED),
            Line::from("Run `tgk --group <name> <command>` to create one (starts at max 1).")
                .fg(MUTED),
        ]);
        f.render_widget(hint.block(panel("Groups", focused)), area);
        return;
    }
    let rows = view.groups.iter().map(|g| {
        let max = if g.max == 0 {
            Cell::from("PAUSED").fg(WARN)
        } else {
            Cell::from(g.max.to_string())
        };
        Row::new(vec![
            Cell::from(g.name.clone()),
            max,
            count_cell(g.running, OK),
            count_cell(g.waiting, WARN),
            Cell::from(or_dash(g.longest_wait_ms, fmt_elapsed)),
            Cell::from(or_dash(g.longest_run_ms, fmt_elapsed)),
            Cell::from(cpu_text(g.avg_cpu)),
            Cell::from(or_dash(g.avg_rss, fmt_bytes)),
            Cell::from(or_dash(g.p50_run_ms, fmt_elapsed)),
            count_cell(usize::try_from(g.timeouts).unwrap_or(usize::MAX), BAD),
        ])
    });
    let widths = [
        Constraint::Min(14),
        Constraint::Length(6),
        Constraint::Length(4),
        Constraint::Length(5),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(8),
    ];
    let table = Table::new(rows, widths)
        .header(header(&[
            "GROUP",
            "MAX",
            "RUN",
            "WAIT",
            "LONG WAIT",
            "LONG RUN",
            "CPU/RUN",
            "RSS/RUN",
            "P50 RUN",
            "TIMEOUTS",
        ]))
        .block(panel("Groups", focused))
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▶ ");
    f.render_stateful_widget(
        table,
        area,
        &mut TableState::default().with_selected(Some(app.group)),
    );
}

fn entry_state(e: &EntryStatus) -> Cell<'static> {
    match (e.running, e.position, e.disconnected) {
        (true, _, true) => Cell::from("RUN?").fg(MUTED),
        (false, _, true) => Cell::from("WAIT?").fg(MUTED),
        (true, _, false) => Cell::from("RUN").fg(OK),
        (false, Some(p), false) => Cell::from(format!("#{p} WAIT")).fg(WARN),
        (false, None, false) => Cell::from("WAIT").fg(WARN),
    }
}

fn draw_entries(f: &mut Frame, app: &App, view: &View, area: Rect) {
    let focused = app.focus == Focus::Entries;
    let Some(g) = app.selected_group(view) else {
        f.render_widget(panel("Entries", focused), area);
        return;
    };
    let title = match g.max_runtime_ms {
        Some(rt) => format!("{} entries · max runtime {}", g.name, fmt_duration(rt)),
        None => format!("{} entries", g.name),
    };
    if g.entries.is_empty() {
        let empty = Paragraph::new("Nothing queued or running.").fg(MUTED);
        f.render_widget(empty.block(panel(&title, focused)), area);
        return;
    }
    let rows = g.entries.iter().map(|e| {
        let short_id = &e.id[e.id.len().saturating_sub(8)..];
        Row::new(vec![
            entry_state(e),
            Cell::from(short_id.to_string()).fg(MUTED),
            Cell::from(e.cli_pid.to_string()),
            Cell::from(fmt_elapsed(e.waited_ms)),
            Cell::from(or_dash(e.run_ms, fmt_elapsed)),
            Cell::from(cpu_text(e.cpu)),
            Cell::from(or_dash(e.rss, fmt_bytes)),
            Cell::from(e.command.clone()),
            Cell::from(e.cwd.clone()).fg(MUTED),
        ])
    });
    let widths = [
        Constraint::Length(7),
        Constraint::Length(8),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Length(5),
        Constraint::Length(6),
        Constraint::Fill(2),
        Constraint::Fill(1),
    ];
    let (highlight, symbol) = if focused {
        (Style::new().add_modifier(Modifier::REVERSED), "▶ ")
    } else {
        (Style::new(), "  ")
    };
    let table = Table::new(rows, widths)
        .header(header(&[
            "STATE", "ID", "PID", "WAITED", "RUNNING", "CPU", "RSS", "COMMAND", "CWD",
        ]))
        .block(panel(&title, focused))
        .row_highlight_style(highlight)
        .highlight_symbol(symbol);
    f.render_stateful_widget(
        table,
        area,
        &mut TableState::default().with_selected(Some(app.entry)),
    );
}

fn bar(label: &str, pct: Option<f64>, width: u16) -> Line<'static> {
    let Some(pct) = pct else {
        return Line::from(format!("{label:<5}sampling…")).fg(MUTED);
    };
    let target = pct / 100.0 * f64::from(width);
    let filled = (0..width)
        .take_while(|i| f64::from(*i) + 0.5 < target)
        .count();
    let empty = usize::from(width) - filled;
    Line::from(vec![
        Span::raw(format!("{label:<5}")),
        Span::styled("█".repeat(filled), Style::new().fg(load_color(pct))),
        Span::styled("░".repeat(empty), Style::new().fg(MUTED)),
        Span::raw(format!(" {pct:>3.0}%")),
    ])
}

fn draw_system(f: &mut Frame, view: &View, area: Rect) {
    let width = area.width.saturating_sub(13);
    let ram = if view.total_mem > 0 {
        fmt_bytes(view.total_mem)
    } else {
        "-".into()
    };
    let lines = vec![
        bar("CPU", view.cpu, width),
        bar("MEM", view.mem, width),
        Line::from(format!("SWAP {}", or_dash(view.swap, fmt_bytes))).fg(MUTED),
        Line::from(format!("{} cores · {ram} RAM", view.ncpu)).fg(MUTED),
    ];
    f.render_widget(Paragraph::new(lines).block(panel("System", false)), area);
}

fn draw_suggestions(f: &mut Frame, app: &App, view: &View, area: Rect) {
    let mut lines = Vec::new();
    if view.suggestions.is_empty() {
        lines.push(Line::from("No suggestions.").fg(MUTED));
        lines.push(Line::from("Checked every 30s once a minute of load samples exists.").fg(MUTED));
    }
    for (i, s) in view.suggestions.iter().enumerate() {
        let selected = i == app.suggestion;
        let direction = if s.to > s.from {
            "▲ more"
        } else {
            "▼ less"
        };
        let marker = if selected { "▶ " } else { "  " };
        let head = format!(
            "{marker}#{} {} {} → {} ({direction})",
            s.id, s.group, s.from, s.to
        );
        let style = if selected {
            Style::new().bold()
        } else {
            Style::new()
        };
        lines.push(Line::from(head).style(style));
        lines.push(Line::from(format!("    {}", s.reason)).fg(MUTED));
    }
    if !view.suggestions.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from("[a] accept  [d] dismiss  [n] next").fg(ACCENT));
    }
    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(panel("Suggestions", false));
    f.render_widget(widget, area);
}

fn draw_footer(f: &mut Frame, area: Rect) {
    let keys = [
        ("↑↓", "select"),
        ("tab", "pane"),
        ("+/-", "max"),
        ("r", "runtime"),
        ("x", "kick"),
        ("[ ]", "move"),
        ("s", "settings"),
        ("h", "history"),
        ("?", "help"),
        ("q", "quit"),
    ];
    let spans: Vec<Span> = keys
        .iter()
        .flat_map(|(k, d)| {
            [
                Span::styled(format!(" {k} "), Style::new().fg(ACCENT).bold()),
                Span::styled(format!("{d} "), Style::new().fg(MUTED)),
            ]
        })
        .collect();
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn modal(f: &mut Frame, title: &str, width: u16, height: u16) -> Rect {
    let screen = f.area();
    let area = screen.centered(
        Constraint::Length(width.min(screen.width)),
        Constraint::Length(height.min(screen.height)),
    );
    let block = Block::bordered()
        .title(format!(" {title} "))
        .border_style(Style::new().fg(ACCENT))
        .title_style(Style::new().bold());
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    area.inner(Margin::new(2, 1))
}

fn draw_overlay(f: &mut Frame, app: &App, view: &View) {
    match &app.overlay {
        Overlay::None => {}
        Overlay::Help => draw_help(f),
        Overlay::History => draw_history(f, view),
        Overlay::Settings(selected) => draw_settings(f, view, *selected),
        Overlay::Input {
            title, buf, error, ..
        } => draw_input(f, title, buf, error.as_deref()),
        Overlay::Confirm { msg, .. } => draw_confirm(f, msg),
    }
}

fn draw_help(f: &mut Frame) {
    let rows = [
        ("↑/↓ or j/k", "select group / entry"),
        ("tab, ←/→", "switch between groups and entries"),
        ("+ / -", "raise / lower selected group's max (0 = paused)"),
        ("r", "set selected group's max runtime"),
        ("x", "kick selected entry (asks first)"),
        ("[ / ]", "move selected waiting entry up / down"),
        ("a / d / n", "accept / dismiss / next suggestion"),
        ("s", "server settings"),
        ("h", "change history (TUI and CLI)"),
        ("q", "quit (queues persist; CLIs reconnect)"),
        ("esc", "close any dialog"),
    ];
    let inner = modal(f, "Help", 66, u16_len(rows.len()) + 4);
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("{k:<14}"), Style::new().fg(ACCENT).bold()),
                Span::raw(*d),
            ])
        })
        .chain([
            Line::from(""),
            Line::from("Agents: every setting is also `tgk config set <key> <value>`.").fg(MUTED),
        ])
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_history(f: &mut Frame, view: &View) {
    let screen = f.area();
    let inner = modal(
        f,
        "Change history",
        screen.width.saturating_sub(8),
        screen.height.saturating_sub(4),
    );
    if view.audit.is_empty() {
        f.render_widget(Paragraph::new("No changes recorded yet.").fg(MUTED), inner);
        return;
    }
    let now = now_ms();
    let lines: Vec<Line> = view
        .audit
        .iter()
        .map(|a| {
            Line::from(vec![
                Span::styled(
                    format!("{:>8} ago  ", fmt_elapsed(now.saturating_sub(a.ts_ms))),
                    Style::new().fg(MUTED),
                ),
                Span::styled(a.key.clone(), Style::new().bold()),
                Span::raw(format!("  {} → {}  ", a.old, a.new)),
                Span::styled(a.actor.clone(), Style::new().fg(MUTED)),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_settings(f: &mut Frame, view: &View, selected: usize) {
    let inner = modal(f, "Server settings", 60, u16_len(view.settings.len()) + 5);
    let mut lines: Vec<Line> = view
        .settings
        .iter()
        .enumerate()
        .map(|(i, (key, value))| {
            if i == selected {
                Line::from(format!("▶ {key:<26}{value}")).add_modifier(Modifier::REVERSED)
            } else {
                Line::from(format!("  {key:<26}{value}"))
            }
        })
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::from("enter edit · esc close").fg(MUTED));
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_input(f: &mut Frame, title: &str, buf: &str, error: Option<&str>) {
    let inner = modal(f, "Edit", 64, 7);
    let status = match error {
        Some(e) => Line::from(format!("error: {e}")).fg(BAD),
        None => Line::from("enter save · esc cancel").fg(MUTED),
    };
    let lines = vec![
        Line::from(title.to_string()).fg(MUTED),
        Line::from(vec![
            Span::raw("> "),
            Span::raw(buf.to_string()),
            Span::raw("█").fg(ACCENT),
        ]),
        status,
    ];
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn draw_confirm(f: &mut Frame, msg: &str) {
    let inner = modal(f, "Confirm", 64, 6);
    let lines = vec![
        Line::from(msg.to_string()),
        Line::from(""),
        Line::from("y confirm · n/esc cancel").fg(ACCENT),
    ];
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
