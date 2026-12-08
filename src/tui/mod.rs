//! The kanban board. Live: it watches the database and redraws when any agent changes something.

mod ui;

use crate::bulk;
use crate::db::{Comment, Db, Edit, Event, Filter, Link, NewTask, Task};
use crate::watch;
use anyhow::Result;
use ratatui::crossterm::event::{self, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::ListState;
use ratatui::DefaultTerminal;
use std::time::{Duration, Instant};

pub const COLS: [&str; 6] = ["inbox", "todo", "doing", "blocked", "review", "done"];

#[derive(Clone, Copy, PartialEq)]
pub enum InputKind {
    Add,
    Comment,
    Block,
    Filter,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Board,
    Detail,
    Input(InputKind),
    Help,
}

pub struct App {
    pub db: Db,
    pub me: String,
    pub projects: Vec<String>,
    pub project: Option<String>,
    pub epics: Vec<String>,
    pub epic: Option<String>,
    pub tasks: Vec<Task>,
    pub cols: [Vec<usize>; 6],
    pub col: usize,
    pub states: [ListState; 6],
    pub mode: Mode,
    pub input: String,
    pub filter: String,
    pub flash: Option<(String, Instant, bool)>,
    pub events: Vec<Event>,
    pub show_activity: bool,
    pub detail_scroll: u16,
    pub detail: Option<(i64, Vec<Comment>, Vec<Link>)>,
    pub watcher: bool,
    pending_chat: Option<(i64, bool)>,
    dv: i64,
    last_slow: Instant,
}

pub fn run(db: Db, me: String, project: Option<String>) -> Result<()> {
    let mut app = App::new(db, me, project)?;
    // Debug aid: CR_TUI_SNAPSHOT=140x40 renders one frame as text and exits.
    if let Some((w, h)) = std::env::var("CR_TUI_SNAPSHOT").ok().and_then(|s| {
        let (w, h) = s.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    }) {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h))?;
        term.draw(|f| ui::draw(f, &mut app))?;
        let buf = term.backend().buffer();
        for y in 0..h {
            let line: String = (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect();
            println!("{}", line.trim_end());
        }
        return Ok(());
    }
    let mut terminal = ratatui::init();
    let res = app.run(&mut terminal);
    ratatui::restore();
    res
}

impl App {
    fn new(db: Db, me: String, project: Option<String>) -> Result<App> {
        let dv = db.data_version()?;
        let mut app = App {
            db,
            me,
            projects: vec![],
            project,
            epics: vec![],
            epic: None,
            tasks: vec![],
            cols: Default::default(),
            col: 1,
            states: Default::default(),
            mode: Mode::Board,
            input: String::new(),
            filter: String::new(),
            flash: None,
            events: vec![],
            show_activity: true,
            detail_scroll: 0,
            detail: None,
            watcher: false,
            pending_chat: None,
            dv,
            last_slow: Instant::now(),
        };
        app.reload()?;
        // Start on the busiest interesting column.
        if app.cols[1].is_empty() {
            if let Some(c) = [2, 0, 4, 3].into_iter().find(|&c| !app.cols[c].is_empty()) {
                app.col = c;
            }
        }
        Ok(app)
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        loop {
            terminal.draw(|f| ui::draw(f, self))?;
            if event::poll(Duration::from_millis(400))? {
                if let TermEvent::Key(k) = event::read()? {
                    if k.kind == KeyEventKind::Press && self.on_key(k)? {
                        return Ok(());
                    }
                    if let Some((id, stop)) = self.pending_chat.take() {
                        // Hand the terminal to `claude --resume`, then come back to the board.
                        ratatui::restore();
                        let r = crate::agent::open_chat(&self.db, id, stop);
                        *terminal = ratatui::init();
                        terminal.clear()?;
                        self.reload()?;
                        match r {
                            Ok(()) => self.say(format!("back from CR-{id}; its agent is detached again")),
                            Err(e) => self.err(e),
                        }
                    }
                }
            }
            // Someone else (an agent, the CLI) committed a change: refresh.
            let v = self.db.data_version()?;
            if v != self.dv {
                self.dv = v;
                self.reload()?;
            } else if self.last_slow.elapsed() > Duration::from_secs(5) {
                self.last_slow = Instant::now();
                self.watcher = watch::watcher_alive(&self.db);
            }
        }
    }

    pub fn reload(&mut self) -> Result<()> {
        let keep = self.selected().map(|t| t.id);
        self.projects = self.db.projects()?.into_iter().filter(|p| p.total > 0 || Some(&p.name) == self.project.as_ref()).map(|p| p.name).collect();
        self.tasks = self.db.list_tasks(&Filter {
            project: self.project.clone(),
            statuses: COLS.iter().map(|s| s.to_string()).collect(),
            recent_closed_days: Some(7),
            ..Default::default()
        })?;
        let mut epics: Vec<String> = self.tasks.iter().filter_map(|t| t.epic.clone()).collect();
        epics.sort();
        epics.dedup();
        self.epics = epics;
        if self.epic.as_ref().map_or(false, |e| !self.epics.contains(e)) {
            self.epic = None;
        }
        self.rebuild();
        if let Some(id) = keep {
            self.select_id(id, false);
        }
        self.events = self.db.events(None, self.project.as_deref(), None, None, 40)?;
        self.watcher = watch::watcher_alive(&self.db);
        if let Some((id, _, _)) = &self.detail {
            let id = *id;
            self.detail = Some((id, self.db.comments(id)?, self.db.links(id)?));
        }
        Ok(())
    }

    fn rebuild(&mut self) {
        let f = self.filter.to_lowercase();
        let mut cols: [Vec<usize>; 6] = Default::default();
        for (i, t) in self.tasks.iter().enumerate() {
            if let Some(e) = &self.epic {
                if t.epic.as_ref() != Some(e) {
                    continue;
                }
            }
            if !f.is_empty() {
                let hay = format!("cr-{} {} {} {} {}", t.id, t.title, t.tags.join(" "), t.epic.as_deref().unwrap_or(""), t.project).to_lowercase();
                if !f.split_whitespace().all(|w| hay.contains(w)) {
                    continue;
                }
            }
            if let Some(c) = COLS.iter().position(|s| *s == t.status) {
                cols[c].push(i);
            }
        }
        self.cols = cols;
        for c in 0..6 {
            let len = self.cols[c].len();
            let st = &mut self.states[c];
            if len == 0 {
                st.select(None);
            } else {
                st.select(Some(st.selected().unwrap_or(0).min(len - 1)));
            }
        }
    }

    pub fn selected(&self) -> Option<&Task> {
        let row = self.states[self.col].selected()?;
        self.cols[self.col].get(row).map(|&i| &self.tasks[i])
    }

    fn select_id(&mut self, id: i64, follow: bool) {
        for c in 0..6 {
            if let Some(row) = self.cols[c].iter().position(|&i| self.tasks[i].id == id) {
                if follow || c == self.col {
                    self.col = c;
                    self.states[c].select(Some(row));
                }
                return;
            }
        }
    }

    pub fn say(&mut self, msg: impl Into<String>) {
        self.flash = Some((msg.into(), Instant::now(), false));
    }

    fn err(&mut self, e: anyhow::Error) {
        self.flash = Some((format!("{e:#}"), Instant::now(), true));
    }

    /// Run a write, then reload and keep the card selected wherever it went.
    fn act(&mut self, id: i64, f: impl FnOnce(&Db, &str) -> Result<String>) -> Result<()> {
        match f(&self.db, &self.me) {
            Ok(msg) => {
                self.reload()?;
                self.select_id(id, true);
                self.say(msg);
            }
            Err(e) => self.err(e),
        }
        Ok(())
    }

    fn move_selected(&mut self, delta: i32) -> Result<()> {
        let Some(t) = self.selected().cloned() else { return Ok(()) };
        let Some(cur) = COLS.iter().position(|s| *s == t.status) else { return Ok(()) };
        let next = (cur as i32 + delta).clamp(0, 5) as usize;
        if next == cur {
            return Ok(());
        }
        self.act(t.id, |db, me| {
            db.set_status(t.id, COLS[next], me)?;
            Ok(format!("CR-{} → {}", t.id, COLS[next]))
        })
    }

    fn set_selected_status(&mut self, status: &'static str) -> Result<()> {
        let Some(t) = self.selected().cloned() else { return Ok(()) };
        self.act(t.id, |db, me| {
            db.set_status(t.id, status, me)?;
            Ok(format!("CR-{} → {status}", t.id))
        })
    }

    fn cycle<T: Clone + PartialEq>(options: &[T], cur: &Option<T>) -> Option<T> {
        let pos = cur.as_ref().and_then(|c| options.iter().position(|o| o == c));
        match pos {
            None => options.first().cloned(),
            Some(i) if i + 1 < options.len() => Some(options[i + 1].clone()),
            Some(_) => None,
        }
    }

    fn on_key(&mut self, k: KeyEvent) -> Result<bool> {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return Ok(true);
        }
        match self.mode {
            Mode::Input(kind) => self.on_input(kind, k)?,
            Mode::Help => self.mode = Mode::Board,
            Mode::Detail => self.on_detail(k)?,
            Mode::Board => return self.on_board(k),
        }
        Ok(false)
    }

    fn on_board(&mut self, k: KeyEvent) -> Result<bool> {
        let len = self.cols[self.col].len();
        let row = self.states[self.col].selected().unwrap_or(0);
        match k.code {
            KeyCode::Char('q') => return Ok(true),
            KeyCode::Esc => {
                if !self.filter.is_empty() || self.epic.is_some() {
                    self.filter.clear();
                    self.epic = None;
                    self.rebuild();
                } else {
                    return Ok(true);
                }
            }
            KeyCode::Left | KeyCode::Char('h') => self.col = self.col.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => self.col = (self.col + 1).min(5),
            KeyCode::Char(c @ '1'..='6') => self.col = c as usize - '1' as usize,
            KeyCode::Down | KeyCode::Char('j') if len > 0 => self.states[self.col].select(Some((row + 1).min(len - 1))),
            KeyCode::Up | KeyCode::Char('k') if len > 0 => self.states[self.col].select(Some(row.saturating_sub(1))),
            KeyCode::Char('g') | KeyCode::Home if len > 0 => self.states[self.col].select(Some(0)),
            KeyCode::Char('G') | KeyCode::End if len > 0 => self.states[self.col].select(Some(len - 1)),
            KeyCode::Char('H') | KeyCode::Char('<') => self.move_selected(-1)?,
            KeyCode::Char('L') | KeyCode::Char('>') => self.move_selected(1)?,
            KeyCode::Enter | KeyCode::Char(' ') => self.open_detail()?,
            KeyCode::Char('s') => self.start_selected()?,
            KeyCode::Char('d') => self.set_selected_status("done")?,
            KeyCode::Char('X') => self.set_selected_status("dropped")?,
            KeyCode::Char('u') => {
                if let Some(t) = self.selected().cloned() {
                    self.act(t.id, |db, me| {
                        db.release(t.id, me, true)?;
                        Ok(format!("released CR-{}", t.id))
                    })?;
                }
            }
            KeyCode::Char('m') => {
                if let Some(t) = self.selected().cloned() {
                    let manual = t.tags.iter().any(|x| x == "manual");
                    self.act(t.id, |db, me| {
                        let e = if manual { Edit { rm_tags: vec!["manual".into()], ..Default::default() } } else { Edit { add_tags: vec!["manual".into()], ..Default::default() } };
                        db.edit(t.id, &e, me)?;
                        Ok(if manual { format!("CR-{} open to agents again", t.id) } else { format!("CR-{} marked #manual: agents and triggers will skip it", t.id) })
                    })?;
                }
            }
            KeyCode::Char('+') | KeyCode::Char('=') => self.bump_priority(-1)?,
            KeyCode::Char('-') | KeyCode::Char('_') => self.bump_priority(1)?,
            KeyCode::Char('A') => self.assign_selected(false)?,
            KeyCode::Char('W') => self.assign_selected(true)?,
            KeyCode::Char('o') => self.chat_selected(false),
            KeyCode::Char('O') => self.chat_selected(true),
            KeyCode::Char('a') | KeyCode::Char('n') => self.begin_input(InputKind::Add),
            KeyCode::Char('c') if self.selected().is_some() => self.begin_input(InputKind::Comment),
            KeyCode::Char('b') if self.selected().is_some() => self.begin_input(InputKind::Block),
            KeyCode::Char('/') => {
                self.input = self.filter.clone();
                self.mode = Mode::Input(InputKind::Filter);
            }
            KeyCode::Char('p') => {
                self.project = Self::cycle(&self.projects, &self.project);
                self.epic = None;
                self.reload()?;
                self.say(format!("project: {}", self.project.as_deref().unwrap_or("all")));
            }
            KeyCode::Char('e') => {
                self.epic = Self::cycle(&self.epics, &self.epic);
                self.rebuild();
                self.say(format!("epic: {}", self.epic.as_deref().unwrap_or("all")));
            }
            KeyCode::Char('v') => self.show_activity = !self.show_activity,
            KeyCode::Char('r') => {
                self.reload()?;
                self.say("refreshed");
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            _ => {}
        }
        Ok(false)
    }

    fn on_detail(&mut self, k: KeyEvent) -> Result<()> {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.mode = Mode::Board;
                self.detail = None;
            }
            KeyCode::Down | KeyCode::Char('j') => self.detail_scroll = self.detail_scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => self.detail_scroll = self.detail_scroll.saturating_sub(1),
            KeyCode::PageDown => self.detail_scroll = self.detail_scroll.saturating_add(10),
            KeyCode::PageUp => self.detail_scroll = self.detail_scroll.saturating_sub(10),
            KeyCode::Char('c') => self.begin_input(InputKind::Comment),
            KeyCode::Char('b') => self.begin_input(InputKind::Block),
            KeyCode::Char('o') => self.chat_selected(false),
            KeyCode::Char('O') => self.chat_selected(true),
            KeyCode::Char('A') => self.assign_selected(false)?,
            KeyCode::Char('s') => self.start_selected()?,
            KeyCode::Char('d') => self.set_selected_status("done")?,
            KeyCode::Char('H') | KeyCode::Char('<') => self.move_selected(-1)?,
            KeyCode::Char('L') | KeyCode::Char('>') => self.move_selected(1)?,
            KeyCode::Char('+') | KeyCode::Char('=') => self.bump_priority(-1)?,
            KeyCode::Char('-') => self.bump_priority(1)?,
            _ => {}
        }
        Ok(())
    }

    fn begin_input(&mut self, kind: InputKind) {
        self.input.clear();
        self.mode = Mode::Input(kind);
    }

    fn on_input(&mut self, kind: InputKind, k: KeyEvent) -> Result<()> {
        let back = if self.detail.is_some() { Mode::Detail } else { Mode::Board };
        match k.code {
            KeyCode::Esc => {
                if kind == InputKind::Filter {
                    self.filter.clear();
                    self.rebuild();
                }
                self.mode = back;
            }
            KeyCode::Enter => {
                self.mode = back;
                let text = std::mem::take(&mut self.input);
                self.submit(kind, text.trim())?;
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => self.input.clear(),
            KeyCode::Char(c) => self.input.push(c),
            _ => {}
        }
        if kind == InputKind::Filter && matches!(self.mode, Mode::Input(_)) {
            self.filter = self.input.clone();
            self.rebuild();
        }
        Ok(())
    }

    /// Project new tickets go to: the filtered project, else the selected card's.
    pub fn target_project(&self) -> Option<String> {
        self.project.clone().or_else(|| self.selected().map(|t| t.project.clone())).or_else(|| self.projects.first().cloned())
    }

    fn submit(&mut self, kind: InputKind, text: &str) -> Result<()> {
        if text.is_empty() && kind != InputKind::Filter {
            return Ok(());
        }
        match kind {
            InputKind::Filter => {
                self.filter = text.to_string();
                self.rebuild();
            }
            InputKind::Add => {
                let Some(project) = self.target_project() else {
                    self.err(anyhow::anyhow!("no projects yet: run `cr add` inside a repo first"));
                    return Ok(());
                };
                let it = match bulk::parse_line(text) {
                    Ok(it) => it,
                    Err(e) => {
                        self.err(e);
                        return Ok(());
                    }
                };
                let status = it.status.clone().unwrap_or_else(|| COLS[self.col].to_string());
                let res = (|| -> Result<i64> {
                    let pid = self.db.ensure_project(&project, None)?;
                    let t = NewTask { title: it.title.clone(), body: String::new(), status, priority: it.priority.unwrap_or(2), tags: it.tags.clone(), epic: it.epic.clone().or_else(|| self.epic.clone()) };
                    self.db.create_task(pid, &t, &self.me)
                })();
                match res {
                    Ok(id) => self.act(id, |_, _| Ok(format!("created CR-{id} in {project}")))?,
                    Err(e) => self.err(e),
                }
            }
            InputKind::Comment => {
                if let Some(t) = self.selected().cloned() {
                    let body = text.to_string();
                    self.act(t.id, |db, me| {
                        db.add_comment(t.id, me, &body)?;
                        if t.agent_state.is_some() && t.agent_state.as_deref() != Some("chatting") {
                            crate::agent::ensure_watcher(db)?;
                            return Ok(format!("sent to {} (it resumes in a few seconds)", t.agent.clone().unwrap_or_default()));
                        }
                        Ok(format!("commented on CR-{}", t.id))
                    })?;
                }
            }
            InputKind::Block => {
                if let Some(t) = self.selected().cloned() {
                    let reason = text.to_string();
                    self.act(t.id, |db, me| {
                        db.tx(|| {
                            db.add_comment(t.id, me, &format!("Blocked: {reason}"))?;
                            db.set_status(t.id, "blocked", me)
                        })?;
                        Ok(format!("CR-{} blocked", t.id))
                    })?;
                }
            }
        }
        Ok(())
    }

    fn assign_selected(&mut self, worktree: bool) -> Result<()> {
        let Some(t) = self.selected().cloned() else { return Ok(()) };
        self.act(t.id, |db, me| {
            let a = crate::agent::assign(db, t.id, worktree, "", false, me)?;
            Ok(format!("🤖 {} is on CR-{}{}. Comment (c) to steer it, o to chat", a.agent, t.id, if worktree { " in its own worktree" } else { "" }))
        })
    }

    fn chat_selected(&mut self, stop: bool) {
        let Some(t) = self.selected().cloned() else { return };
        if t.session_id.is_none() {
            self.err(anyhow::anyhow!("CR-{} has no agent session. Press A to assign one", t.id));
        } else if t.agent_state.as_deref() == Some("running") && !stop {
            self.err(anyhow::anyhow!("agent-{} is mid-run. Wait, or press O to interrupt and chat", t.id));
        } else {
            self.pending_chat = Some((t.id, stop));
        }
    }

    fn start_selected(&mut self) -> Result<()> {
        let Some(t) = self.selected().cloned() else { return Ok(()) };
        self.act(t.id, |db, me| {
            db.start(t.id, me, true)?;
            Ok(format!("you're on CR-{}", t.id))
        })
    }

    fn bump_priority(&mut self, delta: i64) -> Result<()> {
        let Some(t) = self.selected().cloned() else { return Ok(()) };
        let p = (t.priority + delta).clamp(0, 3);
        if p == t.priority {
            return Ok(());
        }
        self.act(t.id, |db, me| {
            db.edit(t.id, &Edit { priority: Some(p), ..Default::default() }, me)?;
            Ok(format!("CR-{} → p{p}", t.id))
        })
    }

    fn open_detail(&mut self) -> Result<()> {
        let Some(id) = self.selected().map(|t| t.id) else { return Ok(()) };
        self.detail = Some((id, self.db.comments(id)?, self.db.links(id)?));
        self.detail_scroll = 0;
        self.mode = Mode::Detail;
        Ok(())
    }
}
