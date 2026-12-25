use std::{
    io,
    time::{Duration, Instant},
};

use ratatui::{
    Frame, Terminal,
    backend::Backend,
    buffer::{self, Buffer},
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style, Stylize},
    symbols::Marker,
    text::{Line, Span},
    widgets::{
        Axis, Block, Cell, Chart, Clear, Dataset, GraphType, LineGauge, List, ListItem, ListState,
        Padding, Paragraph, Row, Scrollbar, ScrollbarOrientation, ScrollbarState, Table,
        TableState, Wrap,
    },
};

use crate::{
    conn::{Conn, no_server_message},
    proto::{AuditEntry, ConfigItem, Dashboard, EntryStatus, GroupStatus, Req, Resp, Suggestion},
    server::daemon,
    util::{clip, fmt_bytes, fmt_duration, fmt_elapsed, now_ms, one_line},
};

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;
const OK: Color = Color::Green;
const WARN: Color = Color::Yellow;
const BAD: Color = Color::Red;
const REFRESH: Duration = Duration::from_millis(500);
const FRAME: Duration = Duration::from_millis(125);
/// How often every cell is rewritten, so a screen the terminal damaged heals by itself.
const REPAINT: Duration = Duration::from_secs(5);
const MARQUEE_STEP: Duration = Duration::from_millis(250);
const MARQUEE_PAUSE_FRAMES: usize = 4;
const FLASH_FOR: Duration = Duration::from_secs(4);
const TOAST_MAX_WIDTH: u16 = 64;
const TOAST_MAX_CHARS: usize = 240;
const WIDE_LAYOUT: u16 = 140;
const SIDE_WIDTH: u16 = 40;
const SYSTEM_HEIGHT: u16 = 13;
const CPU_COLOR: Color = Color::Cyan;
const SELECTED: Style = Style::new()
    .bg(Color::Indexed(237))
    .add_modifier(Modifier::BOLD);
const MEM_COLOR: Color = Color::Magenta;

fn u16_len(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

#[derive(Default)]
struct View {
    groups: Vec<GroupStatus>,
    cpu: Option<f64>,
    mem: Option<f64>,
    swap: Option<u64>,
    ncpu: usize,
    total_mem: u64,
    cpu_history: Vec<(f64, f64)>,
    mem_history: Vec<(f64, f64)>,
    suggestions: Vec<Suggestion>,
    audit: Vec<AuditEntry>,
    toast: Option<String>,
    settings: Vec<ConfigItem>,
}

fn seconds_ago(now: u64, ts: u64) -> f64 {
    -f64::from(u32::try_from(now.saturating_sub(ts) / 1000).unwrap_or(u32::MAX))
}

impl From<Dashboard> for View {
    fn from(d: Dashboard) -> Self {
        let now = now_ms();
        let last = d.load.last();
        View {
            cpu: last.map(|l| l.cpu),
            mem: last.map(|l| l.mem),
            cpu_history: d
                .load
                .iter()
                .map(|l| (seconds_ago(now, l.ts_ms), l.cpu))
                .collect(),
            mem_history: d
                .load
                .iter()
                .map(|l| (seconds_ago(now, l.ts_ms), l.mem))
                .collect(),
            groups: d.groups,
            swap: d.swap,
            ncpu: d.ncpu,
            total_mem: d.total_mem,
            suggestions: d.suggestions,
            audit: d.audit,
            toast: d.toast,
            settings: d.settings,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Owner,
    Attached,
}

/// How a dashboard ended.
pub enum Exit {
    /// Closed by the user; `serving` if this process is the server.
    Quit { serving: bool },
    /// The server was shut down and the user didn't want it back.
    Stopped { goodbye: String },
    /// Start the server again in this terminal.
    Restart,
}

#[derive(Default)]
struct Remote {
    conn: Option<Conn>,
    /// Who shut the server down, if that's why the connection ended.
    stopped_by: Option<String>,
}

impl Remote {
    fn request(&mut self, req: &Req) -> Result<Resp, String> {
        let conn = match &mut self.conn {
            Some(conn) => conn,
            None => self
                .conn
                .insert(Conn::open().map_err(|e| no_server_message(&e))?),
        };
        // A server that shut down since the last request said so before closing, so read
        // even if sending fails.
        let sent = conn.send(req);
        let reply = match conn.recv() {
            Ok(Some(resp @ Resp::ShuttingDown { .. })) => Ok(Some(resp)),
            reply => sent.and(reply),
        };
        match reply {
            Ok(Some(Resp::ShuttingDown { by })) => {
                self.conn = None;
                self.stopped_by = Some(by);
                Err("the server was shut down".into())
            }
            Ok(Some(Resp::Error { message })) => Err(message),
            Ok(Some(resp)) => Ok(resp),
            Ok(None) => {
                self.conn = None;
                Err("tgk server closed the connection".into())
            }
            Err(e) => {
                self.conn = None;
                Err(format!("lost connection to tgk server: {e}"))
            }
        }
    }

    fn act(&mut self, req: &Req) -> Result<String, String> {
        match self.request(req)? {
            Resp::ConfigChanged { key, old, new } => Ok(format!("{key}: {old} → {new}")),
            Resp::Done { message } => Ok(message),
            other => Err(format!("unexpected reply from server: {other:?}")),
        }
    }

    fn dashboard(&mut self) -> Result<View, String> {
        match self.request(&Req::Dashboard)? {
            Resp::Dashboard(d) => Ok(View::from(*d)),
            other => Err(format!("unexpected reply from server: {other:?}")),
        }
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
    History(usize),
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
    Restart,
}

/// The server was shut down on request; the dashboard asks whether to start it again.
struct Stopped {
    by: String,
    error: Option<String>,
}

struct App {
    mode: Mode,
    offline: Option<String>,
    stopped: Option<Stopped>,
    focus: Focus,
    group: usize,
    entry: usize,
    suggestion: usize,
    overlay: Overlay,
    flash: Option<(String, Instant)>,
    home: String,
    started: Instant,
    scrolling: std::cell::Cell<bool>,
}

pub fn run(mode: Mode) -> io::Result<Exit> {
    let mut term = ratatui::init();
    let mut remote = Remote::default();
    let mut view = View::default();
    let mut app = App::new(mode);
    let mut fetched: Option<Instant> = None;
    let mut repainted: Option<Instant> = None;
    let result = (|| loop {
        if fetched.is_none_or(|at| at.elapsed() >= REFRESH) {
            match remote.dashboard() {
                Ok(fresh) => {
                    view = fresh;
                    app.on_connected();
                }
                Err(e) => app.on_offline(e, remote.stopped_by.take()),
            }
            fetched = Some(Instant::now());
        }
        app.clamp(&view);
        app.scrolling.set(false);
        let full = repainted.is_none_or(|at| at.elapsed() >= REPAINT);
        paint(&mut term, &app, &view, full)?;
        if full {
            repainted = Some(Instant::now());
        }
        let until_fetch = fetched.map_or(REFRESH, |at| REFRESH.saturating_sub(at.elapsed()));
        let wait = if app.scrolling.get() {
            FRAME.min(until_fetch)
        } else {
            until_fetch
        };
        if !event::poll(wait)? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                match app.on_key(key, &mut remote, &view) {
                    Next::Stay => {}
                    Next::Quit => return Ok(app.exit(&view)),
                    Next::Restart if app.mode == Mode::Owner => return Ok(Exit::Restart),
                    Next::Restart => app.restart_in_background(),
                }
                fetched = None;
            }
            // The size may already be back to what ratatui last saw, but the terminal can
            // have dropped cells in between.
            Event::Resize(..) => repainted = None,
            _ => {}
        }
    })();
    ratatui::restore();
    result
}

/// Draws a frame. ratatui only sends the cells that changed since the last one, so
/// anything the terminal lost (or something else wrote over) would stay broken; `full`
/// rewrites every cell, blanks included, without clearing first so it doesn't flicker.
fn paint<B: Backend>(
    term: &mut Terminal<B>,
    app: &App,
    view: &View,
    full: bool,
) -> Result<(), B::Error> {
    let mut frame = None;
    term.draw(|f| {
        draw(f, app, view);
        if full {
            frame = Some(f.buffer_mut().clone());
        }
    })?;
    if let Some(frame) = frame {
        // A private-use symbol no widget draws, so every cell counts as changed.
        let unknown = Buffer::filled(frame.area, buffer::Cell::new("\u{E000}"));
        term.backend_mut().draw(unknown.diff(&frame).into_iter())?;
        term.backend_mut().flush()?;
    }
    Ok(())
}

impl App {
    fn new(mode: Mode) -> Self {
        App {
            mode,
            offline: None,
            stopped: None,
            focus: Focus::Groups,
            group: 0,
            entry: 0,
            suggestion: 0,
            overlay: Overlay::None,
            flash: None,
            home: std::env::var("HOME").unwrap_or_default(),
            started: Instant::now(),
            scrolling: std::cell::Cell::new(false),
        }
    }

    fn on_connected(&mut self) {
        self.offline = None;
        if self.stopped.take().is_some() {
            // Someone started another server; this process no longer runs one.
            self.mode = Mode::Attached;
            self.flash(Ok("the server is back".into()));
        }
    }

    fn on_offline(&mut self, error: String, stopped_by: Option<String>) {
        if let Some(by) = stopped_by {
            self.stopped = Some(Stopped { by, error: None });
            self.overlay = Overlay::None;
        }
        self.offline = self.stopped.is_none().then_some(error);
    }

    fn restart_in_background(&mut self) {
        if let (Err(e), Some(stopped)) = (daemon::start(), &mut self.stopped) {
            stopped.error = Some(e.to_string());
        }
    }

    fn exit(&self, view: &View) -> Exit {
        let Some(stopped) = &self.stopped else {
            return Exit::Quit {
                serving: self.mode == Mode::Owner,
            };
        };
        let running: usize = view.groups.iter().map(|g| g.running).sum();
        let by = tilde(&stopped.by, &self.home);
        let kept = if running > 0 {
            format!("  Running commands keep going without it ({running}).\n")
        } else {
            String::new()
        };
        Exit::Stopped {
            goodbye: format!(
                "The tgk server was stopped by {by}. Goodbye!\n\n{kept}  Start it again with \
                 `tgk server --daemon` (in the background) or `tgk server` (right here)."
            ),
        }
    }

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

    fn on_key(&mut self, key: KeyEvent, remote: &mut Remote, view: &View) -> Next {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Next::Quit;
        }
        if self.stopped.is_some() {
            return match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => Next::Restart,
                KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => Next::Quit,
                _ => Next::Stay,
            };
        }
        match std::mem::replace(&mut self.overlay, Overlay::None) {
            Overlay::None => return self.on_dashboard_key(key, remote, view),
            Overlay::Help => {}
            Overlay::History(scroll) => self.on_history_key(key, scroll, view),
            Overlay::Settings(selected) => self.on_settings_key(key, selected, view),
            Overlay::Input {
                title,
                key: config_key,
                buf,
                error,
            } => self.on_input_key(key, remote, title, config_key, buf, error),
            Overlay::Confirm { msg, action } => {
                return self.on_confirm_key(key, remote, msg, action);
            }
        }
        Next::Stay
    }

    fn on_history_key(&mut self, key: KeyEvent, scroll: usize, view: &View) {
        let last = view.audit.len().saturating_sub(1);
        self.overlay = match key.code {
            KeyCode::Up | KeyCode::Char('k') => Overlay::History(scroll.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => Overlay::History((scroll + 1).min(last)),
            _ => Overlay::None,
        };
    }

    fn on_settings_key(&mut self, key: KeyEvent, selected: usize, view: &View) {
        let last = view.settings.len().saturating_sub(1);
        self.overlay = match key.code {
            KeyCode::Up | KeyCode::Char('k') => Overlay::Settings(selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => Overlay::Settings((selected + 1).min(last)),
            KeyCode::Enter => match view.settings.get(selected) {
                Some(item) => Overlay::Input {
                    title: format!("{} (e.g. 30s, 5m, 7d)", item.key),
                    key: item.key.clone(),
                    buf: item.value.clone(),
                    error: None,
                },
                None => Overlay::None,
            },
            KeyCode::Esc | KeyCode::Char('q' | 's') => Overlay::None,
            _ => Overlay::Settings(selected),
        };
    }

    fn on_input_key(
        &mut self,
        key: KeyEvent,
        remote: &mut Remote,
        title: String,
        config_key: String,
        mut buf: String,
        mut error: Option<String>,
    ) {
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => match remote.act(&Req::ConfigSet {
                key: config_key.clone(),
                value: buf.clone(),
            }) {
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
        remote: &mut Remote,
        msg: String,
        action: Action,
    ) -> Next {
        match key.code {
            KeyCode::Char('y' | 'Y') | KeyCode::Enter => match action {
                Action::Quit => return Next::Quit,
                Action::Kick(id) => {
                    let result = remote.act(&Req::Kick { id });
                    self.flash(result);
                }
            },
            KeyCode::Char('n' | 'N') | KeyCode::Esc => {}
            _ => self.overlay = Overlay::Confirm { msg, action },
        }
        Next::Stay
    }

    fn on_dashboard_key(&mut self, key: KeyEvent, remote: &mut Remote, view: &View) -> Next {
        match key.code {
            KeyCode::Char('q') => return self.ask_quit(view),
            KeyCode::Char('?') => self.overlay = Overlay::Help,
            KeyCode::Char('h') => self.overlay = Overlay::History(0),
            KeyCode::Char('s') => self.overlay = Overlay::Settings(0),
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => self.toggle_focus(),
            KeyCode::Up | KeyCode::Char('k') => self.select_previous(),
            KeyCode::Down | KeyCode::Char('j') => self.select_next(),
            KeyCode::Char('+' | '=') => self.adjust_max(remote, view, 1),
            KeyCode::Char('-') => self.adjust_max(remote, view, -1),
            KeyCode::Char('r') => self.edit_runtime(view),
            KeyCode::Char('p') => self.toggle_pin(remote, view),
            KeyCode::Char('x') => self.confirm_kick(view),
            KeyCode::Char('[') => self.move_selected(remote, view, -1),
            KeyCode::Char(']') => self.move_selected(remote, view, 1),
            KeyCode::Char('n') if !view.suggestions.is_empty() => {
                self.suggestion = (self.suggestion + 1) % view.suggestions.len();
            }
            KeyCode::Char('a') => self.accept_suggestion(remote, view),
            KeyCode::Char('d') => self.dismiss_suggestion(remote, view),
            _ => {}
        }
        Next::Stay
    }

    fn ask_quit(&mut self, view: &View) -> Next {
        let busy: usize = view.groups.iter().map(|g| g.running + g.waiting).sum();
        if busy == 0 || self.mode == Mode::Attached {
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

    fn adjust_max(&mut self, remote: &mut Remote, view: &View, delta: i64) {
        let Some(g) = self.selected_group(view) else {
            return;
        };
        let new = (i64::from(g.max) + delta).max(0);
        let key = format!("group.{}.max", g.name);
        if let Err(e) = remote.act(&Req::ConfigSet {
            key,
            value: new.to_string(),
        }) {
            self.flash(Err(e));
        }
    }

    fn toggle_pin(&mut self, remote: &mut Remote, view: &View) {
        let Some(g) = self.selected_group(view) else {
            return;
        };
        if let Err(e) = remote.act(&Req::ConfigSet {
            key: format!("group.{}.pinned", g.name),
            value: (!g.pinned).to_string(),
        }) {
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
            msg: format!("{what} `{}`?", clip(&one_line(&e.command), 100)),
            action: Action::Kick(e.id.clone()),
        };
    }

    fn move_selected(&mut self, remote: &mut Remote, view: &View, delta: isize) {
        let Some(e) = self.selected_entry(view) else {
            return;
        };
        let Some(position) = e.position else {
            self.flash(Err("only waiting entries can be moved".into()));
            return;
        };
        let to = position.saturating_add_signed(delta).max(1);
        let result = remote.act(&Req::Move {
            id: e.id.clone(),
            to,
        });
        match result {
            Ok(_) => self.entry = self.entry.saturating_add_signed(delta),
            Err(err) => self.flash(Err(err)),
        }
    }

    fn accept_suggestion(&mut self, remote: &mut Remote, view: &View) {
        let Some(s) = view.suggestions.get(self.suggestion) else {
            return;
        };
        let result = remote.act(&Req::SuggestionAccept { id: s.id });
        self.flash(result);
    }

    fn dismiss_suggestion(&mut self, remote: &mut Remote, view: &View) {
        let Some(s) = view.suggestions.get(self.suggestion) else {
            return;
        };
        let result = remote.act(&Req::SuggestionDismiss { id: s.id });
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
    let (queues, system_area, suggestions_area) = if main.width >= WIDE_LAYOUT {
        let [queues, side] =
            Layout::horizontal([Constraint::Min(80), Constraint::Length(SIDE_WIDTH)]).areas(main);
        let [system, suggestions] =
            Layout::vertical([Constraint::Length(SYSTEM_HEIGHT), Constraint::Min(4)]).areas(side);
        (queues, system, suggestions)
    } else {
        let [queues, bottom] =
            Layout::vertical([Constraint::Min(8), Constraint::Length(SYSTEM_HEIGHT)]).areas(main);
        let [system, suggestions] =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .areas(bottom);
        (queues, system, suggestions)
    };
    let groups_height = (u16_len(view.groups.len()) + 3).clamp(5, (queues.height / 2).max(5));
    let [groups_area, entries_area] =
        Layout::vertical([Constraint::Length(groups_height), Constraint::Min(4)]).areas(queues);

    draw_groups(f, app, view, groups_area);
    draw_entries(f, app, view, entries_area);
    draw_system(f, view, system_area);
    draw_suggestions(f, app, view, suggestions_area);
    draw_footer(f, app, footer);
    if let Some(stopped) = &app.stopped {
        draw_stopped(f, app, stopped);
        return;
    }
    draw_toast(f, app, view, main);
    draw_overlay(f, app, view);
}

fn draw_toast(f: &mut Frame, app: &App, view: &View, main: Rect) {
    let offline = app
        .offline
        .as_ref()
        .map(|e| format!("error: {e} · retrying"));
    let Some(msg) = offline
        .as_deref()
        .or(app.flash.as_ref().map(|(m, _)| m.as_str()))
        .or(view.toast.as_deref())
    else {
        return;
    };
    let msg = clip(&one_line(msg), TOAST_MAX_CHARS);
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
        .padding(Padding::horizontal(1));
    f.render_widget(
        Paragraph::new(msg.as_str())
            .wrap(Wrap { trim: true })
            .block(block),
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
        } else if g.pinned {
            Cell::from(Line::from(vec![
                Span::raw(g.max.to_string()),
                Span::raw(" pin").fg(MUTED),
            ]))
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
        .row_highlight_style(SELECTED)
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
    let fixed = [7, 8, 7, 7, 7, 5, 6];
    let chrome = 2 + 2 + u16_len(fixed.len() + 1);
    let free = area
        .width
        .saturating_sub(chrome + fixed.iter().sum::<u16>());
    let command_width = free * 2 / 3;
    let cwd_width = free - command_width;
    let frame = usize::try_from(app.started.elapsed().as_millis() / MARQUEE_STEP.as_millis())
        .unwrap_or_default();
    let fit = |text: &str, width: u16| {
        let text = tilde(text, &app.home);
        let width = usize::from(width);
        if text.chars().count() > width {
            app.scrolling.set(true);
        }
        marquee(&text, width, frame)
    };
    let rows = g.entries.iter().map(|e| {
        let short_id = &e.id[e.id.len().saturating_sub(8)..];
        let command = fit(&one_line(&e.command), command_width);
        let cwd = fit(&e.cwd, cwd_width);
        Row::new(vec![
            entry_state(e),
            Cell::from(short_id.to_string()).fg(MUTED),
            Cell::from(e.cli_pid.to_string()),
            Cell::from(fmt_elapsed(e.waited_ms)),
            Cell::from(or_dash(e.run_ms, fmt_elapsed)),
            Cell::from(cpu_text(e.cpu)),
            Cell::from(or_dash(e.rss, fmt_bytes)),
            Cell::from(command),
            Cell::from(cwd).fg(MUTED),
        ])
    });
    let widths = fixed.map(Constraint::Length).into_iter().chain([
        Constraint::Length(command_width),
        Constraint::Length(cwd_width),
    ]);
    let (highlight, symbol) = if focused {
        (SELECTED, "▶ ")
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
    let visible_rows = usize::from(area.height.saturating_sub(3));
    draw_scrollbar(f, area, g.entries.len(), visible_rows, app.entry);
}

fn tilde(text: &str, home: &str) -> String {
    if home.is_empty() || home == "/" {
        return text.to_string();
    }
    if text == home {
        return "~".to_string();
    }
    text.replace(&format!("{home}/"), "~/")
}

fn marquee(text: &str, width: usize, frame: usize) -> String {
    let overflow = text.chars().count().saturating_sub(width);
    if overflow == 0 {
        return text.to_string();
    }
    let pause = MARQUEE_PAUSE_FRAMES;
    let t = frame % (2 * (overflow + pause));
    let offset = if t < pause {
        0
    } else if t < pause + overflow {
        t - pause
    } else if t < 2 * pause + overflow {
        overflow
    } else {
        2 * (overflow + pause) - t
    };
    text.chars().skip(offset).take(width).collect()
}

fn draw_scrollbar(f: &mut Frame, area: Rect, len: usize, visible: usize, position: usize) {
    if len <= visible {
        return;
    }
    let mut state = ScrollbarState::new(len).position(position);
    f.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight).style(Style::new().fg(MUTED)),
        area.inner(Margin::new(0, 1)),
        &mut state,
    );
}

fn gauge(label: &str, pct: Option<f64>, color: Color) -> LineGauge<'static> {
    let gauge = LineGauge::default()
        .filled_symbol("█")
        .unfilled_symbol("░")
        .unfilled_style(Style::new().fg(MUTED));
    match pct {
        Some(pct) => gauge
            .ratio((pct / 100.0).clamp(0.0, 1.0))
            .label(Line::from(format!("{label} {pct:>3.0}% ")).fg(color))
            .filled_style(Style::new().fg(load_color(pct))),
        None => gauge.label(Line::from(format!("{label}  …  ")).fg(color)),
    }
}

fn draw_system(f: &mut Frame, view: &View, area: Rect) {
    let block = panel("System · last 5 min", false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [cpu, mem, chart, facts] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(inner);
    f.render_widget(gauge("CPU", view.cpu, CPU_COLOR), cpu);
    f.render_widget(gauge("MEM", view.mem, MEM_COLOR), mem);
    draw_load_chart(f, view, chart);
    let ram = if view.total_mem > 0 {
        fmt_bytes(view.total_mem)
    } else {
        "-".into()
    };
    let swap = or_dash(view.swap, fmt_bytes);
    let summary = format!("{} cores · {ram} RAM · swap {swap}", view.ncpu);
    f.render_widget(Paragraph::new(summary).fg(MUTED), facts);
}

fn draw_load_chart(f: &mut Frame, view: &View, area: Rect) {
    let datasets = vec![
        Dataset::default()
            .name("cpu")
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(Style::new().fg(CPU_COLOR))
            .data(&view.cpu_history),
        Dataset::default()
            .name("mem")
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(Style::new().fg(MEM_COLOR))
            .data(&view.mem_history),
    ];
    let chart = Chart::new(datasets)
        .x_axis(Axis::default().bounds([-300.0, 0.0]))
        .y_axis(Axis::default().bounds([0.0, 100.0]))
        .legend_position(None);
    f.render_widget(chart, area);
}

fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines
}

fn suggestion_item(s: &Suggestion, width: usize) -> ListItem<'static> {
    let Suggestion { id, group, .. } = s;
    let head = match s.kind.as_str() {
        "note" => format!("#{id} {group} keep {}", s.from),
        "trial" => format!("#{id} {group} {} → {} (▲ try)", s.from, s.to),
        _ if s.to > s.from => format!("#{id} {group} {} → {} (▲ more)", s.from, s.to),
        _ => format!("#{id} {group} {} → {} (▼ less)", s.from, s.to),
    };
    let head = Line::from(head).bold();
    let reason = wrap_words(&s.reason, width)
        .into_iter()
        .map(|l| Line::from(l).fg(Color::Gray));
    ListItem::new(std::iter::once(head).chain(reason).collect::<Vec<_>>())
}

fn draw_suggestions(f: &mut Frame, app: &App, view: &View, area: Rect) {
    let block = panel("Suggestions", false);
    if view.suggestions.is_empty() {
        let empty = Paragraph::new(vec![
            Line::from("No suggestions.").fg(MUTED),
            Line::from("tgk suggests a limit once your runs back it for 2 hours.").fg(MUTED),
        ])
        .wrap(Wrap { trim: false })
        .block(block);
        f.render_widget(empty, area);
        return;
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [list_area, hint] =
        Layout::vertical([Constraint::Min(2), Constraint::Length(1)]).areas(inner);
    let text_width = usize::from(list_area.width.saturating_sub(2)).max(10);
    let list = List::new(
        view.suggestions
            .iter()
            .map(|s| suggestion_item(s, text_width)),
    )
    .highlight_symbol("▶ ")
    .highlight_style(SELECTED);
    f.render_stateful_widget(
        list,
        list_area,
        &mut ListState::default().with_selected(Some(app.suggestion)),
    );
    let selected = view.suggestions.get(app.suggestion);
    let keys = if selected.is_some_and(|s| s.kind == "note") {
        "[d] dismiss  [n] next"
    } else {
        "[a] accept  [d] dismiss  [n] next"
    };
    let keys = Paragraph::new(keys).fg(ACCENT);
    f.render_widget(keys, hint);
}

fn connection_badge(app: &App) -> Line<'static> {
    if app.stopped.is_some() {
        return Line::from(" ○ stopped ").fg(BAD).bold();
    }
    let (text, color) = match (&app.offline, app.mode) {
        (Some(_), _) => (" ○ reconnecting ", BAD),
        (None, Mode::Owner) => (" ● serving ", OK),
        (None, Mode::Attached) => (" ● attached ", ACCENT),
    };
    Line::from(text).fg(color).bold()
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let badge = connection_badge(app);
    let [keys_area, badge_area] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(u16_len(badge.width())),
    ])
    .areas(area);
    f.render_widget(Paragraph::new(badge), badge_area);
    let keys = [
        ("↑↓", "select"),
        ("tab", "pane"),
        ("+/-", "max"),
        ("r", "runtime"),
        ("p", "pin"),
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
    f.render_widget(Paragraph::new(Line::from(spans)), keys_area);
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
        Overlay::History(scroll) => draw_history(f, view, *scroll),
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
        ("p", "pin / unpin max (pinned: no suggestions for it)"),
        ("x", "kick selected entry (asks first)"),
        ("[ / ]", "move selected waiting entry up / down"),
        ("a / d / n", "accept / dismiss / next suggestion"),
        ("s", "server settings"),
        ("h", "change history (TUI and CLI)"),
        ("q", "quit (queues persist; CLIs reconnect)"),
        ("esc", "close any dialog"),
    ];
    let inner = modal(f, "Help", 66, u16_len(rows.len()) + 4);
    let [keys_area, note] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas(inner);
    let table = Table::new(
        rows.iter()
            .map(|(k, d)| Row::new([Cell::from(*k).fg(ACCENT).bold(), Cell::from(*d)])),
        [Constraint::Length(14), Constraint::Fill(1)],
    );
    f.render_widget(table, keys_area);
    let agents = Paragraph::new("Agents: every setting is also `tgk config set <key> <value>`.")
        .fg(MUTED)
        .block(Block::new().padding(Padding::top(1)));
    f.render_widget(agents, note);
}

fn draw_history(f: &mut Frame, view: &View, scroll: usize) {
    let screen = f.area();
    let area_width = screen.width.saturating_sub(8);
    let inner = modal(
        f,
        "Change history",
        area_width,
        screen.height.saturating_sub(4),
    );
    if view.audit.is_empty() {
        f.render_widget(Paragraph::new("No changes recorded yet.").fg(MUTED), inner);
        return;
    }
    let now = now_ms();
    let rows = view.audit.iter().map(|a| {
        Row::new([
            Cell::from(format!("{} ago", fmt_elapsed(now.saturating_sub(a.ts_ms)))).fg(MUTED),
            Cell::from(a.key.clone()).bold(),
            Cell::from(one_line(&format!("{} → {}", a.old, a.new))),
            Cell::from(a.actor.clone()).fg(MUTED),
        ])
    });
    let table = Table::new(
        rows,
        [
            Constraint::Length(12),
            Constraint::Length(32),
            Constraint::Length(18),
            Constraint::Fill(1),
        ],
    )
    .header(header(&["WHEN", "CHANGE", "VALUE", "BY"]))
    .row_highlight_style(SELECTED);
    f.render_stateful_widget(
        table,
        inner,
        &mut TableState::default().with_selected(Some(scroll)),
    );
    let visible = usize::from(inner.height.saturating_sub(1));
    draw_scrollbar(f, inner, view.audit.len(), visible, scroll);
}

fn draw_settings(f: &mut Frame, view: &View, selected: usize) {
    let inner = modal(f, "Server settings", 60, u16_len(view.settings.len()) + 4);
    let [list_area, hint] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas(inner);
    let items = view
        .settings
        .iter()
        .map(|item| ListItem::new(format!("{:<26}{}", item.key, item.value)));
    let list = List::new(items)
        .highlight_symbol("▶ ")
        .highlight_style(SELECTED);
    f.render_stateful_widget(
        list,
        list_area,
        &mut ListState::default().with_selected(Some(selected)),
    );
    let keys = Paragraph::new("enter edit · esc close")
        .fg(MUTED)
        .block(Block::new().padding(Padding::top(1)));
    f.render_widget(keys, hint);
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

fn draw_stopped(f: &mut Frame, app: &App, stopped: &Stopped) {
    const WIDTH: u16 = 64;
    let by = format!("It was shut down by {}.", tilde(&stopped.by, &app.home));
    let restart = match app.mode {
        Mode::Owner => "Restart it here?",
        Mode::Attached => "Restart it in the background?",
    };
    let mut lines: Vec<Line> = wrap_words(&by, usize::from(WIDTH - 4))
        .into_iter()
        .map(Line::from)
        .collect();
    if let Some(e) = &stopped.error {
        lines.push(Line::from(""));
        lines.push(Line::from(format!("error: {e}")).fg(BAD));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(restart).bold());
    lines.push(Line::from("y restart · n close this dashboard").fg(ACCENT));
    // Room for an error that wraps.
    let height = u16_len(lines.len()) + 2 + if stopped.error.is_some() { 2 } else { 0 };
    let inner = modal(f, "The tgk server stopped", WIDTH, height);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

#[cfg(test)]
mod tests {
    use ratatui::{
        Terminal,
        backend::{Backend, TestBackend},
        buffer,
    };

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::{
        App, Exit, MARQUEE_PAUSE_FRAMES as PAUSE, Mode, Next, Remote, View, marquee, paint, tilde,
        wrap_words,
    };

    #[test]
    fn after_a_shutdown_the_dashboard_asks_and_follows_the_server() {
        let view = View::default();
        let mut remote = Remote::default();
        let mut app = App::new(Mode::Owner);
        let mut press = |app: &mut App, c| {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
            app.on_key(key, &mut remote, &view)
        };
        app.on_offline("gone".into(), Some("pid 7 `tgk shutdown`".into()));
        app.on_offline("still gone".into(), None);
        assert!(
            press(&mut app, '+') == Next::Stay,
            "only y and n do anything"
        );
        assert!(press(&mut app, 'y') == Next::Restart);
        assert!(press(&mut app, 'n') == Next::Quit);
        let Exit::Stopped { goodbye } = app.exit(&view) else {
            panic!("closing the prompt says goodbye")
        };
        assert!(goodbye.contains("pid 7 `tgk shutdown`"), "{goodbye}");

        // Another server came up instead: quitting must not take its socket away.
        app.on_connected();
        assert!(matches!(app.exit(&view), Exit::Quit { serving: false }));
        // Losing it without a shutdown is a reconnect, not a prompt.
        app.on_offline("lost".into(), None);
        assert!(app.stopped.is_none() && app.offline.is_some());
    }

    #[test]
    fn full_repaint_heals_a_screen_the_terminal_damaged() {
        let app = App::new(Mode::Owner);
        let view = View {
            cpu: Some(12.0),
            // Double-width characters must survive a rewrite of every cell.
            toast: Some("max 日本 → 2".into()),
            ..View::default()
        };
        let mut term = Terminal::new(TestBackend::new(77, 38)).unwrap();
        paint(&mut term, &app, &view, true).unwrap();
        let intact = term.backend().buffer().clone();

        // The terminal drops everything and other output lands on top, unknown to ratatui.
        term.backend_mut().clear().unwrap();
        let stray = buffer::Cell::new("X");
        let damage = [(3, 12, &stray), (40, 20, &stray)];
        term.backend_mut().draw(damage.into_iter()).unwrap();

        paint(&mut term, &app, &view, false).unwrap();
        assert_ne!(
            *term.backend().buffer(),
            intact,
            "a normal frame leaves the damage"
        );
        paint(&mut term, &app, &view, true).unwrap();
        assert_eq!(*term.backend().buffer(), intact);
    }

    #[test]
    fn wraps_on_word_boundaries_within_width() {
        let lines = wrap_words(
            "system busy (CPU 90%, memory 39%); e2e uses the most CPU",
            20,
        );
        assert_eq!(
            lines,
            [
                "system busy (CPU",
                "90%, memory 39%);",
                "e2e uses the most",
                "CPU"
            ]
        );
        assert!(lines.iter().all(|l| l.chars().count() <= 20));
    }

    #[test]
    fn keeps_overlong_words_whole() {
        assert_eq!(
            wrap_words("a supercalifragilistic b", 5),
            ["a", "supercalifragilistic", "b"]
        );
    }

    #[test]
    fn tilde_replaces_home_paths_only() {
        let home = "/home/me";
        assert_eq!(tilde("bash /home/me/src/run.sh", home), "bash ~/src/run.sh");
        assert_eq!(tilde("/home/me", home), "~");
        assert_eq!(tilde("/home/meg/src", home), "/home/meg/src");
        assert_eq!(tilde("/home/me/a /home/me/b", home), "~/a ~/b");
    }

    #[test]
    fn marquee_pauses_at_each_end_and_bounces() {
        let text = "abcdefgh";
        let at = |frame| marquee(text, 5, frame);
        assert_eq!(at(0), "abcde");
        assert_eq!(at(PAUSE - 1), "abcde");
        assert_eq!(at(PAUSE + 1), "bcdef");
        assert_eq!(at(PAUSE + 3), "defgh");
        assert_eq!(at(2 * PAUSE + 2), "defgh");
        assert_eq!(at(2 * PAUSE + 4), "cdefg");
        assert_eq!(at(2 * PAUSE + 5), "bcdef");
        assert_eq!(at(2 * PAUSE + 6), "abcde");
        assert!((0..100).all(|f| at(f).chars().count() == 5));
    }

    #[test]
    fn marquee_leaves_text_that_fits() {
        assert_eq!(marquee("make e2e", 20, 37), "make e2e");
        assert_eq!(marquee("make e2e", 8, 37), "make e2e");
    }
}
