//! The kanban board. Live: it watches the database and redraws when any agent changes something.

mod textbox;
mod ui;

use crate::refs::{self, FileRef};
use crate::usage::{self, Meter};
use std::collections::HashMap;
use std::path::PathBuf;
use textbox::TextBox;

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
    TestPlan,
    DeployNotes,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Board,
    Detail,
    Input(InputKind),
    Help,
    Files,
    ConfirmTest,
    Release,
}

/// Things that need the real terminal: the board steps aside while they run.
pub enum External {
    Chat(i64, bool),
    Open(FileRef, Option<PathBuf>),
    EditText,
    Diff(std::process::Command),
    Push(String),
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
    pub tb: TextBox,
    drafts: HashMap<(i64, u8), String>,
    pub filter: String,
    pub flash: Option<(String, Instant, bool)>,
    pub events: Vec<Event>,
    pub show_activity: bool,
    pub detail_scroll: u16,
    pub detail: Option<(i64, Vec<Comment>, Vec<Link>)>,
    pub watcher: bool,
    pending: Option<External>,
    pub files: Vec<FileRef>,
    pub files_state: ListState,
    files_base: Option<PathBuf>,
    files_return: Mode,
    pub usage: Option<(Vec<Meter>, i64)>,
    pub paused: bool,
    kill_armed: Option<Instant>,
    push_armed: Option<Instant>,
    pub release_plan: Option<crate::release::Plan>,
    ship_armed: Option<Instant>,
    /// Unpushed commits for the project in focus: (project, count, branch, policy)
    pub unpushed: Option<(String, usize, String, String)>,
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
    let mut terminal = init_terminal();
    let res = app.run(&mut terminal);
    restore_terminal();
    res
}

fn init_terminal() -> DefaultTerminal {
    let t = ratatui::init();
    let _ = ratatui::crossterm::execute!(std::io::stdout(), ratatui::crossterm::event::EnableBracketedPaste);
    t
}

fn restore_terminal() {
    let _ = ratatui::crossterm::execute!(std::io::stdout(), ratatui::crossterm::event::DisableBracketedPaste);
    ratatui::restore();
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
            tb: TextBox::default(),
            drafts: HashMap::new(),
            filter: String::new(),
            flash: None,
            events: vec![],
            show_activity: true,
            detail_scroll: 0,
            detail: None,
            watcher: false,
            pending: None,
            files: vec![],
            files_state: ListState::default(),
            files_base: None,
            files_return: Mode::Board,
            usage: None,
            paused: false,
            kill_armed: None,
            push_armed: None,
            release_plan: None,
            ship_armed: None,
            unpushed: None,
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
                match event::read()? {
                    TermEvent::Key(k) if k.kind == KeyEventKind::Press => {
                        if self.on_key(k)? {
                            return Ok(());
                        }
                    }
                    TermEvent::Paste(text) => self.on_paste(&text),
                    _ => {}
                }
                if let Some(ext) = self.pending.take() {
                    restore_terminal();
                    let r = self.run_external(ext);
                    *terminal = init_terminal();
                    terminal.clear()?;
                    self.reload()?;
                    match r {
                        Ok(Some(msg)) => self.say(msg),
                        Ok(None) => {}
                        Err(e) => self.err(e),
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
                self.refresh_slow();
            }
        }
    }

    /// Cheap status that changes without a DB write we'd notice: watcher, usage, kill switch.
    fn refresh_slow(&mut self) {
        self.watcher = watch::watcher_alive(&self.db);
        self.paused = crate::agent::paused(&self.db);
        usage::refresh_in_background(&self.db);
        self.usage = usage::cached(&self.db);
        self.unpushed = self.focus_project().and_then(|p| {
            let repo = self.db.project_path(&p).ok()??;
            let (n, branch) = crate::ship::unpushed(&repo)?;
            Some((p.clone(), n, branch, crate::ship::policy(&self.db, &p)))
        });
    }

    /// Project the header talks about: the filtered one, else the selected card's.
    fn focus_project(&self) -> Option<String> {
        self.project.clone().or_else(|| self.selected().map(|t| t.project.clone()))
    }

    /// Run something that owns the terminal (claude chat, editor). The board is suspended.
    fn run_external(&mut self, ext: External) -> Result<Option<String>> {
        match ext {
            External::Chat(id, stop) => {
                crate::agent::open_chat(&self.db, id, stop)?;
                Ok(Some(format!("back from CR-{id}; its agent is detached again")))
            }
            External::Open(f, base) => {
                refs::open(&f, base.as_deref())?;
                Ok(None)
            }
            External::Diff(mut cmd) => {
                cmd.status()?;
                Ok(None)
            }
            External::Push(project) => {
                let repo = self.db.project_path(&project)?.ok_or_else(|| anyhow::anyhow!("no folder on record for {project}"))?;
                println!("\n▲ Code Red: pushing {project}…\n");
                let r = crate::ship::push(&repo);
                match &r {
                    Ok(m) => println!("\n{m}"),
                    Err(e) => println!("\n{e:#}"),
                }
                println!("press Enter to go back to the board");
                let _ = std::io::stdin().read_line(&mut String::new());
                Ok(Some(r?))
            }
            External::EditText => {
                let dir = Db::home().join("tmp");
                std::fs::create_dir_all(&dir)?;
                let path = dir.join(format!("comment-{}.md", std::process::id()));
                std::fs::write(&path, self.tb.value())?;
                let f = FileRef { path: path.to_string_lossy().into(), abs: path.clone(), line: None, col: None, source: String::new() };
                let r = refs::open(&f, None);
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let _ = std::fs::remove_file(&path);
                r?;
                self.tb.set(text.trim_end_matches('\n'));
                Ok(Some("back from the editor: Ctrl+S to send".into()))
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
        self.refresh_slow();
        if let Some((id, _, _)) = &self.detail {
            let id = *id;
            self.detail = Some((id, self.db.comments(id)?, self.db.links(id)?));
            self.files_for_selected()?;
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
            Mode::Files => self.on_files(k),
            Mode::ConfirmTest => self.on_confirm_test(k)?,
            Mode::Release => self.on_release(k)?,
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
            KeyCode::Char('K') => self.stop_selected()?,
            KeyCode::Char('!') => self.kill_switch()?,
            KeyCode::Char('f') => self.pick_files()?,
            KeyCode::Char('D') => self.diff_selected(),
            KeyCode::Char('y') => self.approve_selected()?,
            KeyCode::Char('P') => self.push_focus(),
            KeyCode::Char('T') if self.selected().is_some() => self.begin_input(InputKind::TestPlan),
            KeyCode::Char('N') if self.selected().is_some() => self.begin_input(InputKind::DeployNotes),
            KeyCode::Char('R') => self.open_release()?,
            KeyCode::Char('t') => self.confirm_test(),
            KeyCode::Char('a') | KeyCode::Char('n') => self.begin_input(InputKind::Add),
            KeyCode::Char('c') if self.selected().is_some() => self.begin_input(InputKind::Comment),
            KeyCode::Char('b') if self.selected().is_some() => self.begin_input(InputKind::Block),
            KeyCode::Char('/') => {
                self.tb = TextBox::default();
                self.tb.set(&self.filter.clone());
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
            KeyCode::Char('K') => self.stop_selected()?,
            KeyCode::Char('f') => self.pick_files()?,
            KeyCode::Char('D') => self.diff_selected(),
            KeyCode::Char('y') => self.approve_selected()?,
            KeyCode::Char('T') => self.begin_input(InputKind::TestPlan),
            KeyCode::Char('N') => self.begin_input(InputKind::DeployNotes),
            KeyCode::Char('t') => self.confirm_test(),
            KeyCode::Char(c @ '1'..='9') => self.open_file(c as usize - '1' as usize),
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
        let draft = match kind {
            InputKind::Comment | InputKind::Block => self.selected().and_then(|t| self.drafts.get(&(t.id, kind as u8)).cloned()),
            InputKind::TestPlan => self.selected().map(|t| self.drafts.get(&(t.id, kind as u8)).cloned().unwrap_or_else(|| t.test_plan.clone())),
            InputKind::DeployNotes => self.selected().map(|t| self.drafts.get(&(t.id, kind as u8)).cloned().unwrap_or_else(|| t.deploy_notes.clone())),
            _ => None,
        };
        self.tb = TextBox::default();
        self.tb.set(&draft.unwrap_or_default());
        self.mode = Mode::Input(kind);
    }

    pub fn multiline(kind: InputKind) -> bool {
        matches!(kind, InputKind::Comment | InputKind::Block | InputKind::TestPlan | InputKind::DeployNotes)
    }

    fn draft_key(&self, kind: InputKind) -> Option<(i64, u8)> {
        self.selected().map(|t| (t.id, kind as u8))
    }

    fn on_input(&mut self, kind: InputKind, k: KeyEvent) -> Result<()> {
        let back = if self.detail.is_some() { Mode::Detail } else { Mode::Board };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let submit = (ctrl && k.code == KeyCode::Char('s')) || (alt && k.code == KeyCode::Enter) || (k.code == KeyCode::Enter && !Self::multiline(kind));
        if submit {
            self.mode = back;
            let text = self.tb.value();
            if let Some(key) = self.draft_key(kind) {
                self.drafts.remove(&key);
            }
            self.tb.clear();
            return self.submit(kind, text.trim());
        }
        match k.code {
            KeyCode::Esc => {
                match kind {
                    InputKind::Filter => {
                        self.filter.clear();
                        self.rebuild();
                    }
                    InputKind::Comment | InputKind::Block | InputKind::TestPlan | InputKind::DeployNotes => {
                        if let Some(key) = self.draft_key(kind) {
                            if self.tb.is_empty() {
                                self.drafts.remove(&key);
                            } else {
                                self.drafts.insert(key, self.tb.value());
                                self.say("draft kept; it'll be there when you reopen the box");
                            }
                        }
                    }
                    InputKind::Add => {}
                }
                self.mode = back;
            }
            KeyCode::Char('e') if ctrl => self.pending = Some(External::EditText),
            KeyCode::Char('u') if ctrl => self.tb.clear(),
            KeyCode::Char('w') if ctrl => self.tb.delete_word(),
            KeyCode::Backspace if ctrl || alt => self.tb.delete_word(),
            KeyCode::Enter => self.tb.insert('\n'),
            KeyCode::Backspace => self.tb.backspace(),
            KeyCode::Delete => self.tb.delete(),
            KeyCode::Left if ctrl || alt => self.tb.word_left(),
            KeyCode::Right if ctrl || alt => self.tb.word_right(),
            KeyCode::Left => self.tb.left(),
            KeyCode::Right => self.tb.right(),
            KeyCode::Up => self.tb.up(),
            KeyCode::Down => self.tb.down(),
            KeyCode::Home => self.tb.home(),
            KeyCode::End => self.tb.end(),
            KeyCode::Tab => self.tb.insert_str("  "),
            KeyCode::Char(c) if !ctrl => self.tb.insert(c),
            _ => {}
        }
        if kind == InputKind::Filter && matches!(self.mode, Mode::Input(_)) {
            self.filter = self.tb.value();
            self.rebuild();
        }
        Ok(())
    }

    fn on_paste(&mut self, text: &str) {
        if let Mode::Input(kind) = self.mode {
            if Self::multiline(kind) {
                self.tb.insert_str(text);
            } else {
                self.tb.insert_str(&text.replace(['\n', '\r'], " "));
            }
            if kind == InputKind::Filter {
                self.filter = self.tb.value();
                self.rebuild();
            }
        }
    }

    // ----- files -----

    fn files_for_selected(&mut self) -> Result<bool> {
        let Some(t) = self.selected().cloned() else { return Ok(false) };
        let (comments, links) = (self.db.comments(t.id)?, self.db.links(t.id)?);
        self.files = refs::find(&self.db, &t, &comments, &links);
        self.files_base = refs::base_dir(&self.db, &t);
        Ok(!self.files.is_empty())
    }

    fn open_file(&mut self, i: usize) {
        if let Some(f) = self.files.get(i).cloned() {
            self.pending = Some(External::Open(f, self.files_base.clone()));
        }
    }

    fn pick_files(&mut self) -> Result<()> {
        if !self.files_for_selected()? {
            self.say("no file mentions on this ticket");
            return Ok(());
        }
        if self.files.len() == 1 {
            self.open_file(0);
        } else {
            self.files_state.select(Some(0));
            self.files_return = self.mode;
            self.mode = Mode::Files;
        }
        Ok(())
    }

    fn on_files(&mut self, k: KeyEvent) {
        let n = self.files.len();
        let row = self.files_state.selected().unwrap_or(0);
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('f') => self.mode = self.files_return,
            KeyCode::Down | KeyCode::Char('j') if n > 0 => self.files_state.select(Some((row + 1).min(n - 1))),
            KeyCode::Up | KeyCode::Char('k') => self.files_state.select(Some(row.saturating_sub(1))),
            KeyCode::Enter => {
                self.mode = self.files_return;
                self.open_file(row);
            }
            KeyCode::Char(c @ '1'..='9') => {
                self.mode = self.files_return;
                self.open_file(c as usize - '1' as usize);
            }
            _ => {}
        }
    }

    // ----- release -----

    fn open_release(&mut self) -> Result<()> {
        let r = self.db.open_release()?;
        match crate::release::plan(&self.db, r) {
            Ok(p) => {
                self.release_plan = Some(p);
                self.files_return = self.mode;
                self.mode = Mode::Release;
            }
            Err(e) => self.err(e),
        }
        Ok(())
    }

    fn build_release(&mut self) -> Option<(PathBuf, PathBuf)> {
        let p = self.release_plan.as_ref()?;
        let dir = crate::release::out_dir(&p.release);
        match crate::release::build(&self.db, p, &dir, true) {
            Ok(paths) => Some(paths),
            Err(e) => {
                self.err(e);
                None
            }
        }
    }

    fn on_release(&mut self, k: KeyEvent) -> Result<()> {
        let open = |path: PathBuf| External::Open(FileRef { path: path.to_string_lossy().into(), abs: path, line: None, col: None, source: String::new() }, None);
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('R') => {
                self.mode = self.files_return;
                self.release_plan = None;
            }
            KeyCode::Char('b') => {
                if let Some((sql, notes)) = self.build_release() {
                    self.say(format!("built {} and {}", sql.display(), notes.file_name().unwrap_or_default().to_string_lossy()));
                }
            }
            KeyCode::Char('o') => {
                if let Some((sql, _)) = self.build_release() {
                    self.pending = Some(open(sql));
                }
            }
            KeyCode::Char('n') => {
                if let Some((_, notes)) = self.build_release() {
                    self.pending = Some(open(notes));
                }
            }
            KeyCode::Char('S') => {
                let armed = self.ship_armed.map_or(false, |at| at.elapsed() < Duration::from_secs(3));
                if !armed {
                    self.ship_armed = Some(Instant::now());
                    self.flash = Some(("press S again to mark this release shipped".into(), Instant::now(), true));
                    return Ok(());
                }
                self.ship_armed = None;
                if let Some(p) = self.release_plan.take() {
                    match crate::release::ship(&self.db, &p, &self.me, "") {
                        Ok(()) => self.say(format!("🚢 release {} shipped", p.release.name)),
                        Err(e) => self.err(e),
                    }
                    self.mode = self.files_return;
                    self.reload()?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    // ----- testing -----

    fn confirm_test(&mut self) {
        let Some(t) = self.selected().cloned() else { return };
        if t.test_plan.trim().is_empty() {
            self.err(anyhow::anyhow!("CR-{} has no test plan yet. T to write one", t.id));
            return;
        }
        if matches!(t.test_state.as_deref(), Some("queued") | Some("running")) {
            self.say(format!("tester-{} is already {}", t.id, t.test_state.unwrap_or_default()));
            return;
        }
        self.files_return = self.mode;
        self.detail_scroll = if self.mode == Mode::Detail { self.detail_scroll } else { 0 };
        self.mode = Mode::ConfirmTest;
    }

    fn on_confirm_test(&mut self, k: KeyEvent) -> Result<()> {
        match k.code {
            KeyCode::Enter | KeyCode::Char('y') => {
                self.mode = self.files_return;
                if let Some(t) = self.selected().cloned() {
                    self.act(t.id, |db, me| {
                        crate::tester::queue(db, t.id, None, me)?;
                        Ok(format!("🧪 tester-{} starting; its report lands on the ticket", t.id))
                    })?;
                }
            }
            KeyCode::Char('T') | KeyCode::Char('e') => {
                self.mode = self.files_return;
                self.begin_input(InputKind::TestPlan);
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') => self.mode = self.files_return,
            _ => {}
        }
        Ok(())
    }

    // ----- review & push -----

    fn diff_selected(&mut self) {
        let Some(t) = self.selected().cloned() else { return };
        match crate::ship::diff_command(&self.db, &t) {
            Ok(cmd) => self.pending = Some(External::Diff(cmd)),
            Err(e) => self.err(e),
        }
    }

    fn approve_selected(&mut self) -> Result<()> {
        let Some(t) = self.selected().cloned() else { return Ok(()) };
        if crate::ship::policy(&self.db, &t.project) == "on-approve" {
            // Pushing may prompt for credentials: do it with the real terminal.
            match crate::ship::approve(&self.db, t.id, &self.me, None) {
                Ok(m) => {
                    self.reload()?;
                    self.say(m);
                }
                Err(e) => self.err(e),
            }
            return Ok(());
        }
        self.act(t.id, |db, me| crate::ship::approve(db, t.id, me, None))
    }

    fn push_focus(&mut self) {
        let Some(project) = self.focus_project() else {
            self.err(anyhow::anyhow!("pick a project (p) or a card first"));
            return;
        };
        let n = self.unpushed.as_ref().filter(|u| u.0 == project).map(|u| u.1).unwrap_or(0);
        let armed = self.push_armed.map_or(false, |at| at.elapsed() < Duration::from_secs(3));
        if !armed {
            self.push_armed = Some(Instant::now());
            self.flash = Some((format!("press P again to push {n} commit(s) in {project}"), Instant::now(), true));
            return;
        }
        self.push_armed = None;
        self.pending = Some(External::Push(project));
    }

    // ----- kill switch -----

    fn stop_selected(&mut self) -> Result<()> {
        let Some(t) = self.selected().cloned() else { return Ok(()) };
        self.act(t.id, |db, me| {
            let killed = crate::agent::stop(db, t.id, me)?;
            Ok(format!("⏸ agent-{} {}. A resumes it", t.id, if killed { "stopped mid-run" } else { "paused" }))
        })
    }

    fn kill_switch(&mut self) -> Result<()> {
        let armed = self.kill_armed.map_or(false, |at| at.elapsed() < Duration::from_secs(3));
        if !armed {
            self.kill_armed = Some(Instant::now());
            self.flash = Some((
                if self.paused { "press ! again to lift the kill switch and resume agents".into() } else { "⛔ press ! again to STOP ALL agents and triggers".into() },
                Instant::now(),
                true,
            ));
            return Ok(());
        }
        self.kill_armed = None;
        let res = if self.paused {
            crate::agent::resume_all(&self.db, &self.me).map(|n| format!("▶ kill switch off; resumed {n} agent(s)"))
        } else {
            crate::agent::stop_all(&self.db, &self.me).map(|n| format!("⛔ kill switch on: stopped {n} process(es)"))
        };
        self.reload()?;
        match res {
            Ok(m) => self.say(m),
            Err(e) => self.err(e),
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
                        if t.agent_state.as_deref() == Some("paused") {
                            return Ok(format!("commented on CR-{}; its agent is paused (A to resume)", t.id));
                        }
                        if t.agent_state.is_some() && t.agent_state.as_deref() != Some("chatting") {
                            crate::agent::ensure_watcher(db)?;
                            return Ok(format!("sent to {} (it resumes in a few seconds)", t.agent.clone().unwrap_or_default()));
                        }
                        Ok(format!("commented on CR-{}", t.id))
                    })?;
                }
            }
            InputKind::DeployNotes => {
                if let Some(t) = self.selected().cloned() {
                    let notes = text.to_string();
                    self.act(t.id, |db, me| {
                        db.set_deploy_notes(t.id, &notes, me)?;
                        Ok(format!("deploy notes saved on CR-{}", t.id))
                    })?;
                }
            }
            InputKind::TestPlan => {
                if let Some(t) = self.selected().cloned() {
                    let plan = text.to_string();
                    self.act(t.id, |db, me| {
                        db.set_test_plan(t.id, &plan, me)?;
                        Ok(format!("test plan saved on CR-{}. t to start the testing agent", t.id))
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
        if t.agent_state.as_deref() == Some("paused") {
            return self.act(t.id, |db, me| {
                crate::agent::resume(db, t.id, me, None)?;
                Ok(format!("▶ agent-{} resuming", t.id))
            });
        }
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
            self.pending = Some(External::Chat(t.id, stop));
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
        self.files_for_selected()?;
        self.detail_scroll = 0;
        self.mode = Mode::Detail;
        Ok(())
    }
}
