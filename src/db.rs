//! Storage layer. One SQLite file (WAL mode) shared by every project, agent and the TUI.

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension, Row};
use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;

pub const STATUSES: &[&str] = &["inbox", "todo", "doing", "blocked", "review", "done", "dropped"];
pub const OPEN_STATUSES: &[&str] = &["inbox", "todo", "doing", "blocked", "review"];
const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%SZ','now')";

const SCHEMA_V1: &str = r#"
CREATE TABLE projects(
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  path TEXT,
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE TABLE epics(
  id INTEGER PRIMARY KEY,
  project_id INTEGER NOT NULL REFERENCES projects(id),
  key TEXT NOT NULL,
  title TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'open',
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
  UNIQUE(project_id, key)
);
CREATE TABLE tasks(
  id INTEGER PRIMARY KEY,
  project_id INTEGER NOT NULL REFERENCES projects(id),
  epic_id INTEGER REFERENCES epics(id),
  title TEXT NOT NULL,
  body TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'todo',
  priority INTEGER NOT NULL DEFAULT 2,
  tags TEXT NOT NULL DEFAULT '',
  claimed_by TEXT,
  claimed_at TEXT,
  created_by TEXT,
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
  updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
  closed_at TEXT
);
CREATE INDEX tasks_project_status ON tasks(project_id, status);
CREATE INDEX tasks_epic ON tasks(epic_id);
CREATE TABLE comments(
  id INTEGER PRIMARY KEY,
  task_id INTEGER NOT NULL REFERENCES tasks(id),
  author TEXT NOT NULL,
  body TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE INDEX comments_task ON comments(task_id);
CREATE TABLE links(
  id INTEGER PRIMARY KEY,
  task_id INTEGER NOT NULL REFERENCES tasks(id),
  kind TEXT NOT NULL,
  ref TEXT NOT NULL,
  note TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
  UNIQUE(task_id, kind, ref)
);
CREATE INDEX links_ref ON links(ref);
CREATE TABLE events(
  id INTEGER PRIMARY KEY,
  task_id INTEGER,
  actor TEXT NOT NULL,
  kind TEXT NOT NULL,
  detail TEXT NOT NULL DEFAULT '',
  new_status TEXT,
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE INDEX events_task ON events(task_id);
CREATE TABLE triggers(
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  project TEXT,
  on_status TEXT NOT NULL,
  command TEXT NOT NULL,
  prompt TEXT NOT NULL DEFAULT '',
  enabled INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE TABLE trigger_runs(
  id INTEGER PRIMARY KEY,
  trigger_id INTEGER NOT NULL,
  event_id INTEGER NOT NULL,
  task_id INTEGER NOT NULL,
  pid INTEGER,
  log_path TEXT,
  started_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
  finished_at TEXT,
  exit_code INTEGER,
  UNIQUE(trigger_id, event_id)
);
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE VIRTUAL TABLE tasks_fts USING fts5(title, body, tags, tokenize='porter unicode61');
CREATE VIRTUAL TABLE comments_fts USING fts5(body, tokenize='porter unicode61');
CREATE TRIGGER tasks_ai AFTER INSERT ON tasks BEGIN
  INSERT INTO tasks_fts(rowid, title, body, tags) VALUES (new.id, new.title, new.body, new.tags);
END;
CREATE TRIGGER tasks_au AFTER UPDATE OF title, body, tags ON tasks BEGIN
  DELETE FROM tasks_fts WHERE rowid = old.id;
  INSERT INTO tasks_fts(rowid, title, body, tags) VALUES (new.id, new.title, new.body, new.tags);
END;
CREATE TRIGGER tasks_ad AFTER DELETE ON tasks BEGIN
  DELETE FROM tasks_fts WHERE rowid = old.id;
END;
CREATE TRIGGER comments_ai AFTER INSERT ON comments BEGIN
  INSERT INTO comments_fts(rowid, body) VALUES (new.id, new.body);
END;
CREATE TRIGGER comments_ad AFTER DELETE ON comments BEGIN
  DELETE FROM comments_fts WHERE rowid = old.id;
END;
"#;

const SCHEMA_VERSION: i64 = 4;

const SCHEMA_V4: &str = r#"
CREATE TABLE releases(
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  status TEXT NOT NULL DEFAULT 'open',
  notes TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
  shipped_at TEXT
);
ALTER TABLE tasks ADD COLUMN release_id INTEGER;
ALTER TABLE tasks ADD COLUMN release_pos INTEGER;
ALTER TABLE tasks ADD COLUMN deploy_notes TEXT NOT NULL DEFAULT '';
CREATE TABLE sql_scripts(
  id INTEGER PRIMARY KEY,
  task_id INTEGER NOT NULL,
  path TEXT NOT NULL,
  excluded INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
  UNIQUE(task_id, path)
);
"#;

const SCHEMA_V3: &str = r#"
ALTER TABLE tasks ADD COLUMN test_plan TEXT NOT NULL DEFAULT '';
ALTER TABLE tasks ADD COLUMN test_state TEXT;
"#;

const SCHEMA_V2: &str = r#"
ALTER TABLE tasks ADD COLUMN session_id TEXT;
ALTER TABLE tasks ADD COLUMN agent TEXT;
ALTER TABLE tasks ADD COLUMN agent_state TEXT;
ALTER TABLE tasks ADD COLUMN agent_cwd TEXT;
ALTER TABLE tasks ADD COLUMN agent_seen INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN agent_extra TEXT NOT NULL DEFAULT '';
CREATE INDEX tasks_agent_state ON tasks(agent_state);
CREATE TABLE agent_runs(
  id INTEGER PRIMARY KEY,
  task_id INTEGER NOT NULL,
  session_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  pid INTEGER,
  out_path TEXT,
  log_path TEXT,
  started_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
  finished_at TEXT,
  exit_code INTEGER
);
"#;

#[derive(Serialize, Clone, Debug)]
pub struct Task {
    pub id: i64,
    pub project: String,
    pub epic: Option<String>,
    pub title: String,
    pub body: String,
    pub status: String,
    pub priority: i64,
    pub tags: Vec<String>,
    pub claimed_by: Option<String>,
    pub claimed_at: Option<String>,
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    /// Detached agent: its Claude session, identity, state and working dir.
    pub session_id: Option<String>,
    pub agent: Option<String>,
    pub agent_state: Option<String>,
    pub agent_cwd: Option<String>,
    /// Recommended testing steps, written by the agent before review, editable by the human.
    pub test_plan: String,
    /// queued | running | pass | fail | blocked | stopped
    pub test_state: Option<String>,
    /// Release this ticket ships in, and what prod needs for it.
    pub release: Option<String>,
    pub deploy_notes: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Comment {
    pub id: i64,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Link {
    pub kind: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub note: String,
    pub created_at: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Event {
    pub id: i64,
    pub task_id: Option<i64>,
    pub project: Option<String>,
    pub title: Option<String>,
    pub actor: String,
    pub kind: String,
    pub detail: String,
    pub new_status: Option<String>,
    pub created_at: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Epic {
    pub id: i64,
    pub project: String,
    pub key: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub open: i64,
    pub done: i64,
    pub total: i64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub path: Option<String>,
    pub open: i64,
    pub total: i64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Trigger {
    pub id: i64,
    pub name: String,
    pub project: Option<String>,
    pub on_status: String,
    pub command: String,
    pub prompt: String,
    pub enabled: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct TriggerRun {
    pub id: i64,
    pub trigger: String,
    pub task_id: i64,
    pub pid: Option<i64>,
    pub log_path: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub exit_code: Option<i64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Release {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub notes: String,
    pub created_at: String,
    pub shipped_at: Option<String>,
    pub tickets: i64,
}

pub struct OpenRun {
    pub id: i64,
    pub task: i64,
    pub pid: Option<i64>,
    pub out: Option<String>,
    pub log: Option<String>,
    /// start | resume | test
    pub kind: String,
}

#[derive(Default, Clone)]
pub struct Filter {
    pub project: Option<String>,
    pub statuses: Vec<String>,
    pub epic: Option<String>,
    pub tag: Option<String>,
    pub claimed_by: Option<String>,
    /// Keep done/dropped tasks only if they closed within this many days.
    pub recent_closed_days: Option<i64>,
    pub limit: Option<i64>,
}

pub struct NewTask {
    pub title: String,
    pub body: String,
    pub status: String,
    pub priority: i64,
    pub tags: Vec<String>,
    pub epic: Option<String>,
}

#[derive(Default)]
pub struct Edit {
    pub title: Option<String>,
    pub body: Option<String>,
    pub append: Option<String>,
    pub priority: Option<i64>,
    /// Some(None) clears the epic.
    pub epic: Option<Option<String>>,
    pub add_tags: Vec<String>,
    pub rm_tags: Vec<String>,
}

// ---------- parsing helpers ----------

pub fn normalize_status(s: &str) -> Result<&'static str> {
    Ok(match s.trim().to_lowercase().as_str() {
        "inbox" | "new" | "triage" => "inbox",
        "todo" | "backlog" | "ready" | "open" => "todo",
        "doing" | "wip" | "progress" | "in-progress" | "inprogress" | "active" | "started" => "doing",
        "blocked" | "block" | "waiting" | "hold" => "blocked",
        "review" | "testing" | "test" | "qa" => "review",
        "done" | "closed" | "complete" | "completed" | "fixed" | "resolved" => "done",
        "dropped" | "drop" | "wontfix" | "cancelled" | "canceled" => "dropped",
        other => bail!("unknown status '{other}' (use: {})", STATUSES.join(" ")),
    })
}

pub fn parse_id(s: &str) -> Result<i64> {
    let t = s.trim().trim_start_matches('#');
    let t = if t.len() > 3 && t[..3].eq_ignore_ascii_case("cr-") { &t[3..] } else { t };
    t.parse().map_err(|_| anyhow!("bad ticket id '{s}' (use 42 or CR-42)"))
}

pub fn parse_priority(s: &str) -> Result<i64> {
    Ok(match s.trim().to_lowercase().trim_start_matches('p') {
        "0" | "crit" | "critical" | "urgent" => 0,
        "1" | "high" => 1,
        "2" | "med" | "medium" | "normal" => 2,
        "3" | "low" => 3,
        _ => bail!("bad priority '{s}' (use p0..p3)"),
    })
}

pub fn norm_tag(s: &str) -> String {
    s.trim().trim_start_matches('#').to_lowercase().replace(char::is_whitespace, "-")
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().to_lowercase().chars() {
        if c.is_alphanumeric() {
            out.push(c)
        } else if !out.ends_with('-') {
            out.push('-')
        }
    }
    out.trim_matches('-').to_string()
}

fn split_tags(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

fn join_tags(v: &[String]) -> String {
    if v.is_empty() {
        String::new()
    } else {
        format!(" {} ", v.join(" "))
    }
}

/// Is the agent holding a claim still alive? `claude-<pid>` identities are checked against
/// /proc so claims held by closed sessions don't block anyone.
pub fn claim_alive(actor: &str) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(pid) = actor.strip_prefix("claude-").and_then(|p| p.parse::<u32>().ok()) {
        return std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|c| c.trim() == "claude")
            .unwrap_or(false);
    }
    let _ = actor;
    true
}

/// Friendly label for an actor: auto session ids become "agent".
pub fn actor_label(actor: &str, me: &str) -> String {
    if actor == me {
        "you".into()
    } else if actor.starts_with("claude-") && actor[7..].chars().all(|c| c.is_ascii_digit()) {
        "agent".into()
    } else {
        actor.to_string()
    }
}

fn to_fts(q: &str, joiner: &str) -> String {
    let terms: Vec<String> = q
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()).replace('"', ""))
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\"*"))
        .collect();
    terms.join(joiner)
}

fn task_from_row(r: &Row) -> rusqlite::Result<Task> {
    let tags: String = r.get(7)?;
    Ok(Task {
        id: r.get(0)?,
        project: r.get(1)?,
        epic: r.get(2)?,
        title: r.get(3)?,
        body: r.get(4)?,
        status: r.get(5)?,
        priority: r.get(6)?,
        tags: split_tags(&tags),
        claimed_by: r.get(8)?,
        claimed_at: r.get(9)?,
        created_by: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        closed_at: r.get(13)?,
        session_id: r.get(14)?,
        agent: r.get(15)?,
        agent_state: r.get(16)?,
        agent_cwd: r.get(17)?,
        test_plan: r.get(18)?,
        test_state: r.get(19)?,
        release: r.get(20)?,
        deploy_notes: r.get(21)?,
    })
}

const TASK_SELECT: &str = "SELECT t.id, p.name, e.key, t.title, t.body, t.status, t.priority, t.tags, \
  t.claimed_by, t.claimed_at, t.created_by, t.created_at, t.updated_at, t.closed_at, \
  t.session_id, t.agent, t.agent_state, t.agent_cwd, t.test_plan, t.test_state, \
  rl.name, t.deploy_notes \
  FROM tasks t JOIN projects p ON p.id = t.project_id LEFT JOIN epics e ON e.id = t.epic_id \
  LEFT JOIN releases rl ON rl.id = t.release_id";

const STATUS_RANK: &str = "CASE t.status WHEN 'doing' THEN 0 WHEN 'review' THEN 1 WHEN 'blocked' THEN 2 \
  WHEN 'todo' THEN 3 WHEN 'inbox' THEN 4 WHEN 'done' THEN 5 ELSE 6 END";

// ---------- database ----------

pub struct Db {
    pub conn: Connection,
}

impl Db {
    pub fn home() -> PathBuf {
        if let Ok(p) = std::env::var("CODERED_HOME") {
            return PathBuf::from(p);
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(".codered")
    }

    pub fn path() -> PathBuf {
        Self::home().join("codered.db")
    }

    pub fn open() -> Result<Db> {
        let path = Self::path();
        std::fs::create_dir_all(path.parent().unwrap())
            .with_context(|| format!("creating {}", path.display()))?;
        let conn = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL;")?;
        let db = Db { conn };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let version = || -> Result<i64> { Ok(self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?) };
        if version()? >= SCHEMA_VERSION {
            return Ok(());
        }
        // Re-check inside the write lock: another process may have just migrated.
        self.tx(|| {
            let v = version()?;
            if v < 1 {
                self.conn.execute_batch(SCHEMA_V1)?;
            }
            if v < 2 {
                self.conn.execute_batch(SCHEMA_V2)?;
            }
            if v < 3 {
                self.conn.execute_batch(SCHEMA_V3)?;
            }
            if v < 4 {
                self.conn.execute_batch(SCHEMA_V4)?;
            }
            self.conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
            Ok(())
        })
    }

    /// Run `f` inside BEGIN IMMEDIATE so concurrent agents serialize on writes.
    pub fn tx<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f() {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn data_version(&self) -> Result<i64> {
        Ok(self.conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn log(&self, task: Option<i64>, actor: &str, kind: &str, detail: &str, new_status: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO events(task_id, actor, kind, detail, new_status) VALUES (?1,?2,?3,?4,?5)",
            params![task, actor, kind, detail, new_status],
        )?;
        Ok(())
    }

    // ----- projects & epics -----

    pub fn ensure_project(&self, name: &str, path: Option<&str>) -> Result<i64> {
        Ok(self.conn.query_row(
            "INSERT INTO projects(name, path) VALUES (?1, ?2) \
             ON CONFLICT(name) DO UPDATE SET path = COALESCE(projects.path, excluded.path) RETURNING id",
            params![name, path],
            |r| r.get(0),
        )?)
    }

    pub fn project_by_path(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT name FROM projects WHERE path=?1", [path], |r| r.get(0))
            .optional()?)
    }

    pub fn project_id(&self, name: &str) -> Result<i64> {
        self.conn
            .query_row("SELECT id FROM projects WHERE name=?1", [name], |r| r.get(0))
            .optional()?
            .ok_or_else(|| anyhow!("no project named '{name}' (see `cr project ls`)"))
    }

    pub fn project_path(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT path FROM projects WHERE name=?1", [name], |r| r.get(0))
            .optional()?
            .flatten())
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        let mut st = self.conn.prepare(
            "SELECT p.id, p.name, p.path, \
             COALESCE(SUM(CASE WHEN t.status IN ('inbox','todo','doing','blocked','review') THEN 1 ELSE 0 END),0), \
             COUNT(t.id) FROM projects p LEFT JOIN tasks t ON t.project_id = p.id GROUP BY p.id ORDER BY p.name",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Project { id: r.get(0)?, name: r.get(1)?, path: r.get(2)?, open: r.get(3)?, total: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn rename_project(&self, old: &str, new: &str) -> Result<()> {
        let n = self.conn.execute("UPDATE projects SET name=?2 WHERE name=?1", params![old, new])?;
        if n == 0 {
            bail!("no project named '{old}'")
        }
        Ok(())
    }

    /// Returns (epic id, created?)
    pub fn ensure_epic(&self, project_id: i64, key: &str, title: Option<&str>) -> Result<(i64, bool)> {
        let key = slug(key);
        if key.is_empty() {
            bail!("empty epic key")
        }
        if let Some(id) = self
            .conn
            .query_row("SELECT id FROM epics WHERE project_id=?1 AND key=?2", params![project_id, key], |r| r.get(0))
            .optional()?
        {
            return Ok((id, false));
        }
        let id = self.conn.query_row(
            "INSERT INTO epics(project_id, key, title) VALUES (?1,?2,?3) RETURNING id",
            params![project_id, key, title.unwrap_or(&key)],
            |r| r.get(0),
        )?;
        Ok((id, true))
    }

    pub fn update_epic(&self, project_id: i64, key: &str, title: Option<&str>, desc: Option<&str>, status: Option<&str>) -> Result<()> {
        let (id, _) = self.ensure_epic(project_id, key, title)?;
        if let Some(t) = title {
            self.conn.execute("UPDATE epics SET title=?2 WHERE id=?1", params![id, t])?;
        }
        if let Some(d) = desc {
            self.conn.execute("UPDATE epics SET description=?2 WHERE id=?1", params![id, d])?;
        }
        if let Some(s) = status {
            self.conn.execute("UPDATE epics SET status=?2 WHERE id=?1", params![id, s])?;
        }
        Ok(())
    }

    pub fn epics(&self, project: Option<&str>) -> Result<Vec<Epic>> {
        let mut sql = String::from(
            "SELECT e.id, p.name, e.key, e.title, e.description, e.status, \
             COALESCE(SUM(CASE WHEN t.status IN ('inbox','todo','doing','blocked','review') THEN 1 ELSE 0 END),0), \
             COALESCE(SUM(CASE WHEN t.status='done' THEN 1 ELSE 0 END),0), COUNT(t.id) \
             FROM epics e JOIN projects p ON p.id = e.project_id LEFT JOIN tasks t ON t.epic_id = e.id",
        );
        let mut ps: Vec<Value> = vec![];
        if let Some(p) = project {
            sql.push_str(" WHERE p.name = ?");
            ps.push(Value::Text(p.into()));
        }
        sql.push_str(" GROUP BY e.id ORDER BY p.name, e.status DESC, e.key");
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(ps.iter()), |r| {
            Ok(Epic {
                id: r.get(0)?,
                project: r.get(1)?,
                key: r.get(2)?,
                title: r.get(3)?,
                description: r.get(4)?,
                status: r.get(5)?,
                open: r.get(6)?,
                done: r.get(7)?,
                total: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ----- tasks -----

    pub fn create_task(&self, project_id: i64, t: &NewTask, actor: &str) -> Result<i64> {
        let epic_id = match &t.epic {
            Some(e) => Some(self.ensure_epic(project_id, e, None)?.0),
            None => None,
        };
        let id: i64 = self.conn.query_row(
            "INSERT INTO tasks(project_id, epic_id, title, body, status, priority, tags, created_by, closed_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8, CASE WHEN ?5 IN ('done','dropped') THEN strftime('%Y-%m-%dT%H:%M:%SZ','now') END) RETURNING id",
            params![project_id, epic_id, t.title, t.body, t.status, t.priority, join_tags(&t.tags), actor],
            |r| r.get(0),
        )?;
        self.log(Some(id), actor, "create", &t.title, Some(&t.status))?;
        Ok(id)
    }

    pub fn get_task(&self, id: i64) -> Result<Task> {
        self.conn
            .query_row(&format!("{TASK_SELECT} WHERE t.id = ?1"), [id], task_from_row)
            .optional()?
            .ok_or_else(|| anyhow!("CR-{id} not found"))
    }

    pub fn list_tasks(&self, f: &Filter) -> Result<Vec<Task>> {
        let mut sql = format!("{TASK_SELECT} WHERE 1=1");
        let mut ps: Vec<Value> = vec![];
        if let Some(p) = &f.project {
            sql.push_str(" AND p.name = ?");
            ps.push(Value::Text(p.clone()));
        }
        if !f.statuses.is_empty() {
            sql.push_str(&format!(" AND t.status IN ({})", vec!["?"; f.statuses.len()].join(",")));
            ps.extend(f.statuses.iter().map(|s| Value::Text(s.clone())));
        }
        if let Some(e) = &f.epic {
            sql.push_str(" AND e.key = ?");
            ps.push(Value::Text(slug(e)));
        }
        if let Some(t) = &f.tag {
            sql.push_str(" AND t.tags LIKE ?");
            ps.push(Value::Text(format!("% {} %", norm_tag(t))));
        }
        if let Some(c) = &f.claimed_by {
            sql.push_str(" AND t.claimed_by = ?");
            ps.push(Value::Text(c.clone()));
        }
        if let Some(d) = f.recent_closed_days {
            sql.push_str(&format!(
                " AND (t.status NOT IN ('done','dropped') OR t.closed_at >= strftime('%Y-%m-%dT%H:%M:%SZ','now','-{d} days'))"
            ));
        }
        sql.push_str(&format!(" ORDER BY {STATUS_RANK}, CASE WHEN t.status IN ('done','dropped') THEN 0 ELSE t.priority END, t.closed_at DESC, t.id"));
        if let Some(n) = f.limit {
            sql.push_str(&format!(" LIMIT {n}"));
        }
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(ps.iter()), task_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_status(&self, id: i64, status: &str, actor: &str) -> Result<(String, Task)> {
        let old = self.get_task(id)?;
        if old.status == status {
            return Ok((old.status.clone(), old));
        }
        let closing = status == "done" || status == "dropped";
        self.conn.execute(
            &format!(
                "UPDATE tasks SET status=?1, updated_at={NOW}, \
                 closed_at = CASE WHEN ?2 THEN {NOW} ELSE NULL END, \
                 claimed_by = CASE WHEN ?2 THEN NULL ELSE claimed_by END, \
                 claimed_at = CASE WHEN ?2 THEN NULL ELSE claimed_at END WHERE id=?3"
            ),
            params![status, closing, id],
        )?;
        self.log(Some(id), actor, "status", &format!("{} → {}", old.status, status), Some(status))?;
        Ok((old.status, self.get_task(id)?))
    }

    pub fn claim(&self, id: i64, actor: &str, force: bool) -> Result<Task> {
        let t = self.get_task(id)?;
        let mut stale = false;
        if let Some(c) = &t.claimed_by {
            if c == actor {
                return Ok(t);
            }
            stale = !claim_alive(c);
            if !force && !stale {
                bail!(
                    "CR-{id} is claimed by {c} since {}. Pick another ticket, or use --force to take it over.",
                    t.claimed_at.as_deref().unwrap_or("?")
                );
            }
        }
        let take = force || stale;
        let n = self.conn.execute(
            &format!(
                "UPDATE tasks SET claimed_by=?1, claimed_at={NOW}, updated_at={NOW} \
                 WHERE id=?2 AND (claimed_by IS NULL OR claimed_by=?1 OR ?3)"
            ),
            params![actor, id, take],
        )?;
        if n == 0 {
            bail!("CR-{id} was just claimed by someone else");
        }
        let detail = match (&t.claimed_by, stale) {
            (Some(prev), true) => format!("took over stale claim from {prev}"),
            (Some(prev), false) => format!("took over from {prev}"),
            _ => String::new(),
        };
        self.log(Some(id), actor, "claim", &detail, None)?;
        self.get_task(id)
    }

    pub fn release(&self, id: i64, actor: &str, force: bool) -> Result<()> {
        let t = self.get_task(id)?;
        match &t.claimed_by {
            None => return Ok(()),
            Some(c) if c != actor && !force && claim_alive(c) => {
                bail!("CR-{id} is claimed by {c}, not you (use --force)")
            }
            _ => {}
        }
        self.conn.execute(
            &format!("UPDATE tasks SET claimed_by=NULL, claimed_at=NULL, updated_at={NOW} WHERE id=?1"),
            [id],
        )?;
        self.log(Some(id), actor, "release", "", None)?;
        Ok(())
    }

    pub fn start(&self, id: i64, actor: &str, force: bool) -> Result<Task> {
        self.tx(|| {
            self.claim(id, actor, force)?;
            Ok(self.set_status(id, "doing", actor)?.1)
        })
    }

    /// Atomically claim the highest-priority unclaimed todo in a project.
    pub fn next(&self, project: &str, epic: Option<&str>, actor: &str) -> Result<Option<Task>> {
        self.tx(|| {
            let mut sql = String::from(
                "SELECT t.id, t.claimed_by FROM tasks t JOIN projects p ON p.id=t.project_id \
                 LEFT JOIN epics e ON e.id=t.epic_id WHERE p.name=?1 AND t.status='todo' \
                 AND t.tags NOT LIKE '% manual %'",
            );
            let mut ps: Vec<Value> = vec![Value::Text(project.into())];
            if let Some(e) = epic {
                sql.push_str(" AND e.key=?2");
                ps.push(Value::Text(slug(e)));
            }
            sql.push_str(" ORDER BY t.priority, t.id");
            let candidates: Vec<(i64, Option<String>)> = {
                let mut st = self.conn.prepare(&sql)?;
                let rows = st.query_map(params_from_iter(ps.iter()), |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for (id, claimed) in candidates {
                if claimed.as_deref().map_or(true, |c| c == actor || !claim_alive(c)) {
                    self.claim(id, actor, false)?;
                    return Ok(Some(self.set_status(id, "doing", actor)?.1));
                }
            }
            Ok(None)
        })
    }

    pub fn edit(&self, id: i64, e: &Edit, actor: &str) -> Result<Task> {
        self.tx(|| {
            let t = self.get_task(id)?;
            let mut changed = vec![];
            if let Some(title) = &e.title {
                self.conn.execute("UPDATE tasks SET title=?2 WHERE id=?1", params![id, title])?;
                changed.push("title".to_string());
            }
            if let Some(body) = &e.body {
                self.conn.execute("UPDATE tasks SET body=?2 WHERE id=?1", params![id, body])?;
                changed.push("body".into());
            }
            if let Some(extra) = &e.append {
                let body = if t.body.trim().is_empty() { extra.clone() } else { format!("{}\n\n{}", t.body.trim_end(), extra) };
                self.conn.execute("UPDATE tasks SET body=?2 WHERE id=?1", params![id, body])?;
                changed.push("body+".into());
            }
            if let Some(p) = e.priority {
                self.conn.execute("UPDATE tasks SET priority=?2 WHERE id=?1", params![id, p])?;
                changed.push(format!("p{}→p{}", t.priority, p));
            }
            if let Some(epic) = &e.epic {
                let pid = self.project_id(&t.project)?;
                let eid = match epic {
                    Some(k) => Some(self.ensure_epic(pid, k, None)?.0),
                    None => None,
                };
                self.conn.execute("UPDATE tasks SET epic_id=?2 WHERE id=?1", params![id, eid])?;
                changed.push(format!("epic={}", epic.as_deref().unwrap_or("none")));
            }
            if !e.add_tags.is_empty() || !e.rm_tags.is_empty() {
                let mut tags = t.tags.clone();
                for a in &e.add_tags {
                    let a = norm_tag(a);
                    if !a.is_empty() && !tags.contains(&a) {
                        tags.push(a);
                    }
                }
                let rm: Vec<String> = e.rm_tags.iter().map(|s| norm_tag(s)).collect();
                tags.retain(|x| !rm.contains(x));
                self.conn.execute("UPDATE tasks SET tags=?2 WHERE id=?1", params![id, join_tags(&tags)])?;
                changed.push("tags".into());
            }
            if changed.is_empty() {
                bail!("nothing to change");
            }
            self.conn.execute(&format!("UPDATE tasks SET updated_at={NOW} WHERE id=?1"), [id])?;
            self.log(Some(id), actor, "edit", &changed.join(", "), None)?;
            self.get_task(id)
        })
    }

    pub fn add_comment(&self, id: i64, actor: &str, body: &str) -> Result<i64> {
        self.get_task(id)?;
        let cid = self.conn.query_row(
            "INSERT INTO comments(task_id, author, body) VALUES (?1,?2,?3) RETURNING id",
            params![id, actor, body],
            |r| r.get(0),
        )?;
        self.conn.execute(&format!("UPDATE tasks SET updated_at={NOW} WHERE id=?1"), [id])?;
        let preview: String = body.lines().next().unwrap_or("").chars().take(80).collect();
        self.log(Some(id), actor, "comment", &preview, None)?;
        Ok(cid)
    }

    pub fn comments(&self, id: i64) -> Result<Vec<Comment>> {
        let mut st = self
            .conn
            .prepare("SELECT id, author, body, created_at FROM comments WHERE task_id=?1 ORDER BY id")?;
        let rows = st.query_map([id], |r| {
            Ok(Comment { id: r.get(0)?, author: r.get(1)?, body: r.get(2)?, created_at: r.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_link(&self, id: i64, kind: &str, reference: &str, note: &str, actor: &str) -> Result<bool> {
        self.get_task(id)?;
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO links(task_id, kind, ref, note) VALUES (?1,?2,?3,?4)",
            params![id, kind, reference, note],
        )?;
        if n > 0 {
            let short: String = reference.chars().take(10).collect();
            self.log(Some(id), actor, "link", &format!("{kind} {short} {note}"), None)?;
        }
        Ok(n > 0)
    }

    pub fn links(&self, id: i64) -> Result<Vec<Link>> {
        let mut st = self
            .conn
            .prepare("SELECT kind, ref, note, created_at FROM links WHERE task_id=?1 ORDER BY id")?;
        let rows = st.query_map([id], |r| {
            Ok(Link { kind: r.get(0)?, reference: r.get(1)?, note: r.get(2)?, created_at: r.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn events(&self, task: Option<i64>, project: Option<&str>, since: Option<&str>, after_id: Option<i64>, limit: i64) -> Result<Vec<Event>> {
        let mut sql = String::from(
            "SELECT ev.id, ev.task_id, p.name, t.title, ev.actor, ev.kind, ev.detail, ev.new_status, ev.created_at \
             FROM events ev LEFT JOIN tasks t ON t.id = ev.task_id LEFT JOIN projects p ON p.id = t.project_id WHERE 1=1",
        );
        let mut ps: Vec<Value> = vec![];
        if let Some(t) = task {
            sql.push_str(" AND ev.task_id = ?");
            ps.push(Value::Integer(t));
        }
        if let Some(p) = project {
            sql.push_str(" AND p.name = ?");
            ps.push(Value::Text(p.into()));
        }
        if let Some(s) = since {
            sql.push_str(" AND ev.created_at >= strftime('%Y-%m-%dT%H:%M:%SZ','now', ?)");
            ps.push(Value::Text(s.into()));
        }
        if let Some(a) = after_id {
            sql.push_str(" AND ev.id > ?");
            ps.push(Value::Integer(a));
            sql.push_str(&format!(" ORDER BY ev.id ASC LIMIT {limit}"));
        } else {
            sql.push_str(&format!(" ORDER BY ev.id DESC LIMIT {limit}"));
        }
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(ps.iter()), |r| {
            Ok(Event {
                id: r.get(0)?,
                task_id: r.get(1)?,
                project: r.get(2)?,
                title: r.get(3)?,
                actor: r.get(4)?,
                kind: r.get(5)?,
                detail: r.get(6)?,
                new_status: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn max_event_id(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT COALESCE(MAX(id),0) FROM events", [], |r| r.get(0))?)
    }

    /// Full-text search over titles, bodies, tags and comments, plus commit hashes.
    /// Returns tasks with a snippet, best match first.
    pub fn search(&self, q: &str, raw: bool, project: Option<&str>, limit: i64) -> Result<Vec<(Task, String)>> {
        let mut hits: Vec<(i64, String)> = vec![];
        let word = q.trim();
        if word.len() >= 6 && !word.contains(' ') && word.chars().all(|c| c.is_ascii_hexdigit()) {
            let mut st = self.conn.prepare("SELECT task_id, kind, ref, note FROM links WHERE ref LIKE ?1 || '%'")?;
            let rows = st.query_map([word.to_lowercase()], |r| {
                Ok((r.get::<_, i64>(0)?, format!("{} {} {}", r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))
            })?;
            for r in rows {
                hits.push(r?);
            }
        }
        let queries: Vec<String> = if raw { vec![q.to_string()] } else { vec![to_fts(q, " "), to_fts(q, " OR ")] };
        let sql = "SELECT task_id, MIN(score), snip FROM ( \
             SELECT rowid AS task_id, bm25(tasks_fts, 10.0, 1.0, 5.0) AS score, \
                    snippet(tasks_fts, -1, '«', '»', '…', 12) AS snip FROM tasks_fts WHERE tasks_fts MATCH ?1 \
             UNION ALL \
             SELECT c.task_id, bm25(comments_fts) AS score, snippet(comments_fts, 0, '«', '»', '…', 12) AS snip \
             FROM comments_fts JOIN comments c ON c.id = comments_fts.rowid WHERE comments_fts MATCH ?1 \
           ) GROUP BY task_id ORDER BY MIN(score) LIMIT ?2";
        for fq in queries {
            if fq.trim().is_empty() {
                continue;
            }
            let mut st = self.conn.prepare(sql)?;
            let rows = st.query_map(params![fq, limit * 5], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(2)?)))?;
            let mut found = false;
            for r in rows {
                let (id, snip) = r?;
                if !hits.iter().any(|(h, _)| *h == id) {
                    hits.push((id, snip));
                    found = true;
                }
            }
            if found {
                break; // AND matched; skip the looser OR pass
            }
        }
        let mut out = vec![];
        for (id, snip) in hits {
            let t = self.get_task(id)?;
            if project.map_or(true, |p| p == t.project) {
                out.push((t, snip.replace('\n', " ")));
            }
            if out.len() as i64 >= limit {
                break;
            }
        }
        Ok(out)
    }

    // ----- triggers -----

    pub fn add_trigger(&self, name: &str, project: Option<&str>, on_status: &str, command: &str, prompt: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "INSERT INTO triggers(name, project, on_status, command, prompt) VALUES (?1,?2,?3,?4,?5) RETURNING id",
            params![name, project, on_status, command, prompt],
            |r| r.get(0),
        )?)
    }

    pub fn triggers(&self) -> Result<Vec<Trigger>> {
        let mut st = self
            .conn
            .prepare("SELECT id, name, project, on_status, command, prompt, enabled FROM triggers ORDER BY id")?;
        let rows = st.query_map([], |r| {
            Ok(Trigger {
                id: r.get(0)?,
                name: r.get(1)?,
                project: r.get(2)?,
                on_status: r.get(3)?,
                command: r.get(4)?,
                prompt: r.get(5)?,
                enabled: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_trigger_enabled(&self, id: i64, on: bool) -> Result<()> {
        if self.conn.execute("UPDATE triggers SET enabled=?2 WHERE id=?1", params![id, on])? == 0 {
            bail!("no trigger #{id}")
        }
        Ok(())
    }

    pub fn remove_trigger(&self, id: i64) -> Result<()> {
        if self.conn.execute("DELETE FROM triggers WHERE id=?1", [id])? == 0 {
            bail!("no trigger #{id}")
        }
        Ok(())
    }

    /// Reserve a (trigger, event) pair. Returns the run id only for the first watcher to ask,
    /// so several `cr watch` processes never double-fire.
    pub fn reserve_run(&self, trigger_id: i64, event_id: i64, task_id: i64) -> Result<Option<i64>> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO trigger_runs(trigger_id, event_id, task_id) VALUES (?1,?2,?3)",
            params![trigger_id, event_id, task_id],
        )?;
        if n == 0 {
            return Ok(None);
        }
        Ok(Some(self.conn.last_insert_rowid()))
    }

    pub fn update_run(&self, run: i64, pid: Option<u32>, log: Option<&str>, exit: Option<i32>, finished: bool) -> Result<()> {
        self.conn.execute(
            &format!(
                "UPDATE trigger_runs SET pid=COALESCE(?2,pid), log_path=COALESCE(?3,log_path), \
                 exit_code=COALESCE(?4,exit_code), finished_at=CASE WHEN ?5 THEN {NOW} ELSE finished_at END WHERE id=?1"
            ),
            params![run, pid, log, exit, finished],
        )?;
        Ok(())
    }

    pub fn runs(&self, limit: i64) -> Result<Vec<TriggerRun>> {
        let mut st = self.conn.prepare(
            "SELECT r.id, COALESCE(g.name, '#' || r.trigger_id), r.task_id, r.pid, r.log_path, r.started_at, r.finished_at, r.exit_code \
             FROM trigger_runs r LEFT JOIN triggers g ON g.id = r.trigger_id ORDER BY r.id DESC LIMIT ?1",
        )?;
        let rows = st.query_map([limit], |r| {
            Ok(TriggerRun {
                id: r.get(0)?,
                trigger: r.get(1)?,
                task_id: r.get(2)?,
                pid: r.get(3)?,
                log_path: r.get(4)?,
                started_at: r.get(5)?,
                finished_at: r.get(6)?,
                exit_code: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ----- detached agents -----

    pub fn assign_agent(&self, id: i64, session: &str, agent: &str, cwd: &str, extra: &str, actor: &str) -> Result<()> {
        // Everything before now counts as seen: the first prompt tells it to read the ticket.
        let upto = self.max_comment_id(id)?;
        self.conn.execute(
            &format!(
                "UPDATE tasks SET session_id=?2, agent=?3, agent_cwd=?4, agent_extra=?5, agent_state='queued', \
                 agent_seen=?6, updated_at={NOW} WHERE id=?1"
            ),
            params![id, session, agent, cwd, extra, upto],
        )?;
        self.log(Some(id), actor, "agent", &format!("assigned to {agent}"), None)?;
        Ok(())
    }

    pub fn agent_extra(&self, id: i64) -> Result<String> {
        Ok(self.conn.query_row("SELECT agent_extra FROM tasks WHERE id=?1", [id], |r| r.get(0))?)
    }

    pub fn set_agent_state(&self, id: i64, state: Option<&str>) -> Result<()> {
        self.conn.execute(&format!("UPDATE tasks SET agent_state=?2, updated_at={NOW} WHERE id=?1"), params![id, state])?;
        Ok(())
    }

    pub fn set_session(&self, id: i64, session: &str) -> Result<()> {
        self.conn.execute("UPDATE tasks SET session_id=?2 WHERE id=?1", params![id, session])?;
        Ok(())
    }

    /// Atomically move an agent from `from` state to running, advancing its seen-cursor.
    /// Only one watcher wins; the rest get false.
    pub fn begin_agent_run(&self, id: i64, from: &str, seen_upto: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE tasks SET agent_state='running', agent_seen=MAX(agent_seen, ?3) WHERE id=?1 AND agent_state=?2",
            params![id, from, seen_upto],
        )?;
        Ok(n == 1)
    }

    pub fn mark_seen(&self, id: i64, upto: i64) -> Result<()> {
        self.conn.execute("UPDATE tasks SET agent_seen=MAX(agent_seen, ?2) WHERE id=?1", params![id, upto])?;
        Ok(())
    }

    pub fn max_comment_id(&self, id: i64) -> Result<i64> {
        Ok(self.conn.query_row("SELECT COALESCE(MAX(id),0) FROM comments WHERE task_id=?1", [id], |r| r.get(0))?)
    }

    /// Comments the agent hasn't been sent yet. Never its own, and never from bots (testers,
    /// review triggers, git): only the human, or a session acting for them, wakes an agent.
    pub fn unseen_comments(&self, id: i64) -> Result<Vec<Comment>> {
        let mut st = self.conn.prepare(
            "SELECT c.id, c.author, c.body, c.created_at FROM comments c JOIN tasks t ON t.id = c.task_id \
             WHERE c.task_id=?1 AND c.id > t.agent_seen AND c.author != COALESCE(t.agent,'') \
             AND c.author NOT LIKE 'tester-%' AND c.author NOT LIKE '%-bot' AND c.author NOT LIKE 'git:%' ORDER BY c.id",
        )?;
        let rows = st.query_map([id], |r| Ok(Comment { id: r.get(0)?, author: r.get(1)?, body: r.get(2)?, created_at: r.get(3)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn agent_tasks(&self) -> Result<Vec<Task>> {
        let mut st = self.conn.prepare(&format!("{TASK_SELECT} WHERE t.agent_state IS NOT NULL ORDER BY t.id"))?;
        let rows = st.query_map([], task_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn unassign_agent(&self, id: i64, actor: &str) -> Result<()> {
        self.conn.execute(
            &format!("UPDATE tasks SET agent_state=NULL, claimed_by=CASE WHEN claimed_by=agent THEN NULL ELSE claimed_by END, updated_at={NOW} WHERE id=?1"),
            [id],
        )?;
        self.log(Some(id), actor, "agent", "unassigned", None)?;
        Ok(())
    }

    pub fn add_agent_run(&self, task: i64, session: &str, kind: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "INSERT INTO agent_runs(task_id, session_id, kind) VALUES (?1,?2,?3) RETURNING id",
            params![task, session, kind],
            |r| r.get(0),
        )?)
    }

    pub fn update_agent_run(&self, run: i64, pid: Option<u32>, out: Option<&str>, log: Option<&str>, exit: Option<i32>, finished: bool) -> Result<()> {
        self.conn.execute(
            &format!(
                "UPDATE agent_runs SET pid=COALESCE(?2,pid), out_path=COALESCE(?3,out_path), log_path=COALESCE(?4,log_path), \
                 exit_code=COALESCE(?5,exit_code), finished_at=CASE WHEN ?6 THEN {NOW} ELSE finished_at END WHERE id=?1"
            ),
            params![run, pid, out, log, exit, finished],
        )?;
        Ok(())
    }

    /// Unfinished agent/test runs.
    pub fn open_agent_runs(&self) -> Result<Vec<OpenRun>> {
        let mut st = self.conn.prepare("SELECT id, task_id, pid, out_path, log_path, kind FROM agent_runs WHERE finished_at IS NULL")?;
        let rows = st.query_map([], |r| Ok(OpenRun { id: r.get(0)?, task: r.get(1)?, pid: r.get(2)?, out: r.get(3)?, log: r.get(4)?, kind: r.get(5)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_test_plan(&self, id: i64, plan: &str, actor: &str) -> Result<()> {
        self.get_task(id)?;
        self.conn.execute(&format!("UPDATE tasks SET test_plan=?2, updated_at={NOW} WHERE id=?1"), params![id, plan])?;
        self.log(Some(id), actor, "testplan", if plan.trim().is_empty() { "cleared" } else { "updated" }, None)?;
        Ok(())
    }

    pub fn set_deploy_notes(&self, id: i64, notes: &str, actor: &str) -> Result<()> {
        self.get_task(id)?;
        self.conn.execute(&format!("UPDATE tasks SET deploy_notes=?2, updated_at={NOW} WHERE id=?1"), params![id, notes])?;
        self.log(Some(id), actor, "deploy", if notes.trim().is_empty() { "notes cleared" } else { "notes updated" }, None)?;
        Ok(())
    }

    // ----- releases -----

    /// The open release, created on first use (named by date).
    pub fn open_release(&self) -> Result<Release> {
        if let Some(r) = self.releases(Some("open"))?.into_iter().next() {
            return Ok(r);
        }
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let mut name = today.clone();
        let mut n = 2;
        while self.conn.query_row("SELECT 1 FROM releases WHERE name=?1", [&name], |_| Ok(())).optional()?.is_some() {
            name = format!("{today}-{n}");
            n += 1;
        }
        self.conn.execute("INSERT INTO releases(name) VALUES (?1)", [&name])?;
        Ok(self.releases(Some("open"))?.into_iter().next().unwrap())
    }

    pub fn releases(&self, status: Option<&str>) -> Result<Vec<Release>> {
        let mut st = self.conn.prepare(
            "SELECT r.id, r.name, r.status, r.notes, r.created_at, r.shipped_at, (SELECT COUNT(*) FROM tasks t WHERE t.release_id = r.id) \
             FROM releases r WHERE (?1 IS NULL OR r.status = ?1) ORDER BY r.id DESC",
        )?;
        let rows = st.query_map([status], |r| {
            Ok(Release { id: r.get(0)?, name: r.get(1)?, status: r.get(2)?, notes: r.get(3)?, created_at: r.get(4)?, shipped_at: r.get(5)?, tickets: r.get(6)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn release_by_name(&self, name: &str) -> Result<Release> {
        self.releases(None)?.into_iter().find(|r| r.name == name).ok_or_else(|| anyhow!("no release named '{name}' (see `cr release ls`)"))
    }

    pub fn release_add(&self, task: i64, release: i64, actor: &str) -> Result<bool> {
        let t = self.get_task(task)?;
        let pos: i64 = self.conn.query_row("SELECT COALESCE(MAX(release_pos),0)+1 FROM tasks WHERE release_id=?1", [release], |r| r.get(0))?;
        let n = self.conn.execute(
            "UPDATE tasks SET release_id=?2, release_pos=?3 WHERE id=?1 AND (release_id IS NULL OR release_id != ?2)",
            params![task, release, pos],
        )?;
        if n > 0 {
            let name: String = self.conn.query_row("SELECT name FROM releases WHERE id=?1", [release], |r| r.get(0))?;
            self.log(Some(task), actor, "release", &format!("added to {name}{}", t.release.map(|o| format!(" (was {o})")).unwrap_or_default()), None)?;
        }
        Ok(n > 0)
    }

    pub fn release_remove(&self, task: i64, actor: &str) -> Result<()> {
        self.conn.execute("UPDATE tasks SET release_id=NULL, release_pos=NULL WHERE id=?1", [task])?;
        self.log(Some(task), actor, "release", "removed from release", None)?;
        Ok(())
    }

    pub fn release_tasks(&self, release: i64) -> Result<Vec<Task>> {
        let mut st = self.conn.prepare(&format!("{TASK_SELECT} WHERE t.release_id = ?1 ORDER BY t.release_pos, t.id"))?;
        let rows = st.query_map([release], task_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn rename_release(&self, id: i64, name: &str) -> Result<()> {
        self.conn.execute("UPDATE releases SET name=?2 WHERE id=?1", params![id, name])?;
        Ok(())
    }

    pub fn ship_release(&self, id: i64, notes: &str) -> Result<()> {
        self.conn.execute(&format!("UPDATE releases SET status='shipped', shipped_at={NOW}, notes=?2 WHERE id=?1"), params![id, notes])?;
        Ok(())
    }

    /// Explicit SQL entries for a ticket: (path, excluded)
    pub fn sql_entries(&self, task: i64) -> Result<Vec<(String, bool)>> {
        let mut st = self.conn.prepare("SELECT path, excluded FROM sql_scripts WHERE task_id=?1 ORDER BY id")?;
        let rows = st.query_map([task], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Include (excluded=false) or exclude a script for a ticket.
    pub fn set_sql(&self, task: i64, path: &str, excluded: bool) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sql_scripts(task_id, path, excluded) VALUES (?1,?2,?3) ON CONFLICT(task_id, path) DO UPDATE SET excluded=excluded.excluded",
            params![task, path, excluded],
        )?;
        Ok(())
    }

    pub fn set_test_state(&self, id: i64, state: Option<&str>) -> Result<()> {
        self.conn.execute(&format!("UPDATE tasks SET test_state=?2, updated_at={NOW} WHERE id=?1"), params![id, state])?;
        Ok(())
    }

    /// Atomically claim a queued test run (only one watcher wins).
    pub fn begin_test_run(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("UPDATE tasks SET test_state='running' WHERE id=?1 AND test_state='queued'", [id])? == 1)
    }

    pub fn tasks_with_test_state(&self, state: &str) -> Result<Vec<Task>> {
        let mut st = self.conn.prepare(&format!("{TASK_SELECT} WHERE t.test_state = ?1 ORDER BY t.id"))?;
        let rows = st.query_map([state], task_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn open_trigger_pids(&self) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare("SELECT pid FROM trigger_runs WHERE finished_at IS NULL AND pid IS NOT NULL")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn running_agent_pid(&self, task: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT pid FROM agent_runs WHERE task_id=?1 AND finished_at IS NULL ORDER BY id DESC LIMIT 1", [task], |r| r.get(0))
            .optional()?
            .flatten())
    }
}
