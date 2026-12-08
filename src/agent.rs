//! Detached agents: one Claude Code session per ticket, steered through ticket comments.
//!
//! Token discipline: the watcher (plain Rust, free) does all the waiting. Claude only runs when
//! there is something new, and a resume carries only the comments it hasn't seen — never the
//! whole thread, never its own replies. Comments arriving close together are batched.

use crate::db::{Comment, Db, Task};
use crate::fmt::ago;
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub const DEFAULT_FLAGS: &str = "--permission-mode acceptEdits --allowedTools \"Read,Edit,Write,Grep,Glob,Bash\" --disallowedTools \"Bash(git push:*)\"";
/// Wait this long after the newest comment before resuming, so a burst becomes one run.
pub const DEBOUNCE_SECS: i64 = 6;

const FIRST_PROMPT: &str = "You are a detached Code Red agent assigned to ticket CR-{id} (project {project}). \
The human is not watching your terminal. They talk to you only through ticket comments, and you get resumed whenever they reply. \
`cr` already knows your identity.
Start with `cr show {id}`, then do the work.

How to communicate:
- Your final message of every run is posted to the ticket as your reply. End each run with 1-4 short sentences: what you did, what's next. Don't `cr comment` that yourself.
- Quick question you can't answer yourself: `cr ask {id} \"question\"`, then end your run. The answer arrives as your next message.
- Needs a real conversation (design decision, unclear scope, more than a couple of sentences): `cr chat-request {id} \"topic\"`, then end your run. The human will open this session interactively.
- When resumed, the new comments are in the message itself. Don't re-read the ticket unless you need something else from it.

Work rules: commit with \"CR-{id}\" in the message. Never `git push`: the human reviews and pushes in batches. Stay in scope (other findings → `cr add \"...\" ~inbox`). When finished, write a test plan with `cr testplan {id} -` (text on stdin): which unit tests to run or add, Playwright UI scenarios if the change touches the web UI (steps + expected result), and anything that needs a human eye. Keep it proportionate to the change. If production needs anything for this change, write deploy notes with `cr deploynotes {id} -`: SQL migration files to run (commit them to the repo and give their paths), env/config changes, manual steps, ordering constraints, rollback. Never apply SQL to shared databases yourself. Then run `cr review {id}` (or `cr done {id}` if trivial).";

pub fn agent_name(id: i64) -> String {
    format!("agent-{id}")
}

pub fn new_uuid() -> Result<String> {
    let u = std::fs::read_to_string("/proc/sys/kernel/random/uuid").context("generating a session id")?;
    Ok(u.trim().to_string())
}

fn valid_session(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

pub fn claude_bin() -> String {
    std::env::var("CR_CLAUDE").unwrap_or_else(|_| "claude".into())
}

pub fn flags(db: &Db) -> String {
    db.meta_get("agent_flags").ok().flatten().unwrap_or_else(|| DEFAULT_FLAGS.into())
}

pub fn first_prompt(t: &Task, extra: &str) -> String {
    let mut p = FIRST_PROMPT.replace("{id}", &t.id.to_string()).replace("{project}", &t.project);
    if !extra.trim().is_empty() {
        p += &format!("\n\nExtra instructions from the human:\n{}", extra.trim());
    }
    p
}

pub fn resume_prompt(t: &Task, comments: &[Comment], me_label: impl Fn(&str) -> String) -> String {
    let mut p = format!("New on CR-{}:\n", t.id);
    for c in comments {
        p += &format!("[{}, {} ago] {}\n", me_label(&c.author), ago(&c.created_at), c.body.trim());
    }
    p += "\n(Continue. End with a short status for the ticket.)";
    p
}

/// Make (or reuse) a git worktree for the ticket on branch cr-<id>.
pub fn make_worktree(repo: &str, project: &str, id: i64) -> Result<String> {
    let dir = Db::home().join("worktrees").join(format!("{project}-CR-{id}"));
    if dir.exists() {
        return Ok(dir.to_string_lossy().into());
    }
    std::fs::create_dir_all(dir.parent().unwrap())?;
    let branch = format!("cr-{id}");
    let has_branch = Command::new("git").args(["-C", repo, "rev-parse", "--verify", "--quiet", &branch]).output()?.status.success();
    let mut args = vec!["-C", repo, "worktree", "add"];
    let d = dir.to_string_lossy().to_string();
    if has_branch {
        args.extend([d.as_str(), branch.as_str()]);
    } else {
        args.extend(["-b", branch.as_str(), d.as_str()]);
    }
    let out = Command::new("git").args(&args).output()?;
    if !out.status.success() {
        bail!("git worktree add failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(d)
}

#[derive(serde::Serialize)]
pub struct Assigned {
    pub task: i64,
    pub agent: String,
    pub session: String,
    pub cwd: String,
    pub started_watcher: bool,
}

pub fn assign(db: &Db, id: i64, worktree: bool, extra: &str, force: bool, me: &str) -> Result<Assigned> {
    let t = db.get_task(id)?;
    if let Some(st) = &t.agent_state {
        bail!("CR-{id} already has an agent ({st}). Comment to direct it, or unassign it first");
    }
    let repo = db
        .project_path(&t.project)?
        .ok_or_else(|| anyhow!("project {} has no folder on record; run `cr ls` inside its repo once", t.project))?;
    let cwd = if worktree { make_worktree(&repo, &t.project, id)? } else { repo };
    let name = agent_name(id);
    let session = new_uuid()?;
    let take = force || t.claimed_by.as_deref() == Some(me);
    db.tx(|| {
        db.claim(id, &name, take)?;
        if t.status != "doing" {
            db.set_status(id, "doing", me)?;
        }
        db.assign_agent(id, &session, &name, &cwd, extra, me)?;
        Ok(())
    })?;
    let started_watcher = ensure_watcher(db)?;
    Ok(Assigned { task: id, agent: name, session, cwd, started_watcher })
}

/// Path to the `cr` binary. A long-running board outlives reinstalls, and then
/// /proc/self/exe reads "…/cr (deleted)": use the new file at that path, else `cr` on PATH.
pub fn self_exe() -> std::path::PathBuf {
    if let Ok(p) = std::env::current_exe() {
        let s = p.to_string_lossy().to_string();
        let path = PathBuf::from(s.strip_suffix(" (deleted)").unwrap_or(&s));
        if path.is_file() {
            return path;
        }
    }
    PathBuf::from("cr")
}

/// Start the watcher in the background if none is alive. It runs agents and triggers.
pub fn ensure_watcher(db: &Db) -> Result<bool> {
    if crate::watch::watcher_alive(db) {
        return Ok(false);
    }
    let exe = self_exe();
    let log = std::fs::OpenOptions::new().create(true).append(true).open(Db::home().join("watch.log"))?;
    let mut cmd = Command::new(exe);
    cmd.args(["watch", "--quiet"]).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()?;
    // Heartbeat on its first loop, so a second caller doesn't start another.
    db.meta_set("watch_heartbeat", &chrono::Utc::now().timestamp().to_string())?;
    Ok(true)
}

pub struct Spawned {
    pub run: i64,
    pub task: i64,
    pub child: Child,
}

/// Launch one headless run: a fresh session (`first`) or a resume with `prompt`.
pub fn spawn_run(db: &Db, t: &Task, prompt: &str, first: bool) -> Result<Spawned> {
    let session = t.session_id.clone().ok_or_else(|| anyhow!("CR-{} has no agent session", t.id))?;
    if !valid_session(&session) {
        bail!("bad session id on CR-{}", t.id);
    }
    let agent = t.agent.clone().unwrap_or_else(|| agent_name(t.id));
    let cwd = t.agent_cwd.clone().filter(|d| Path::new(d).is_dir()).ok_or_else(|| anyhow!("CR-{}: agent folder missing", t.id))?;
    let run = db.add_agent_run(t.id, &session, if first { "start" } else { "resume" })?;
    let dir = Db::home().join("runs");
    std::fs::create_dir_all(&dir)?;
    let out_path: PathBuf = dir.join(format!("CR-{}-agent-{run}.json", t.id));
    let log_path: PathBuf = dir.join(format!("CR-{}-agent-{run}.log", t.id));
    let session_flag = if first { format!("--session-id {session}") } else { format!("--resume {session}") };
    let command = format!("{} -p \"$CR_PROMPT\" {session_flag} --output-format json {}", claude_bin(), flags(db));
    {
        use std::io::Write;
        let mut l = std::fs::File::create(&log_path)?;
        writeln!(l, "# CR-{} {} run {run}\n# cwd: {cwd}\n# command: {command}\n# prompt:\n{prompt}\n# ---- stderr ----", t.id, if first { "start" } else { "resume" })?;
    }
    let log = std::fs::OpenOptions::new().append(true).open(&log_path)?;
    let out = std::fs::File::create(&out_path)?;
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&command)
        .current_dir(&cwd)
        .env("CR_PROMPT", prompt)
        .env("CR_AGENT", &agent)
        .env("CR_TASK_ID", t.id.to_string())
        .env("CR_PROJECT", &t.project)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn()?;
    db.update_agent_run(run, Some(child.id()), Some(&out_path.to_string_lossy()), Some(&log_path.to_string_lossy()), None, false)?;
    db.log(Some(t.id), "watcher", "agent", if first { "started" } else { "resumed" }, None)?;
    Ok(Spawned { run, task: t.id, child })
}

/// A run ended: post the agent's final message as its reply and settle its state.
pub fn finish_run(db: &Db, run: i64, task: i64, exit: Option<i32>, out_path: Option<&str>, log_path: Option<&str>) -> Result<()> {
    db.update_agent_run(run, None, None, None, exit, true)?;
    let t = db.get_task(task)?;
    let agent = t.agent.clone().unwrap_or_else(|| agent_name(task));
    let raw = out_path.and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let parsed: Option<serde_json::Value> = serde_json::from_str(raw.trim()).ok();
    let result = parsed.as_ref().and_then(|v| v.get("result")).and_then(|r| r.as_str()).map(str::trim).unwrap_or("");
    let is_error = parsed.as_ref().and_then(|v| v.get("is_error")).and_then(|e| e.as_bool()).unwrap_or(parsed.is_none());
    if let Some(sid) = parsed.as_ref().and_then(|v| v.get("session_id")).and_then(|s| s.as_str()) {
        if Some(sid) != t.session_id.as_deref() && valid_session(sid) {
            db.set_session(task, sid)?;
        }
    }
    let still_running = t.agent_state.as_deref() == Some("running");
    if t.agent_state.as_deref() == Some("paused") {
        // Stopped on purpose: no failure comment. Post whatever it had said, if anything.
        if !result.is_empty() {
            db.add_comment(task, &agent, result)?;
        }
    } else if is_error || (exit.unwrap_or(0) != 0 && result.is_empty()) {
        let tail: String = log_path
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|l| l.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        let why = if !result.is_empty() { result.to_string() } else { tail };
        db.add_comment(task, &agent, &format!("⚠ agent run failed (exit {}). {}", exit.map_or("?".into(), |c| c.to_string()), why.trim()))?;
        if still_running {
            db.set_agent_state(task, Some("needs_you"))?;
        }
    } else {
        if !result.is_empty() {
            let body: String = if result.chars().count() > 4000 { format!("{}…", result.chars().take(4000).collect::<String>()) } else { result.to_string() };
            db.add_comment(task, &agent, &body)?;
        }
        if still_running {
            db.set_agent_state(task, Some("idle"))?;
        }
    }
    // Its own reply is never news to it.
    db.mark_seen(task, db.max_comment_id(task)?)?;
    Ok(())
}

pub fn kill_group(pid: i64) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
}

/// Global kill switch: while set, the watcher starts no agents and fires no triggers.
pub fn paused(db: &Db) -> bool {
    db.meta_get("agents_paused").ok().flatten().as_deref() == Some("1")
}

/// Interrupt one agent and pause it. Comments won't wake it until it's resumed.
pub fn stop(db: &Db, id: i64, me: &str) -> Result<bool> {
    let t = db.get_task(id)?;
    let Some(state) = t.agent_state.as_deref() else { bail!("CR-{id} has no agent") };
    let was_running = state == "running";
    db.set_agent_state(id, Some("paused"))?; // first, so the reaper knows this was on purpose
    if was_running {
        if let Some(pid) = db.running_agent_pid(id)? {
            kill_group(pid);
        }
    }
    db.log(Some(id), me, "agent", if was_running { "stopped (killed mid-run)" } else { "paused" }, None)?;
    Ok(was_running)
}

pub fn resume(db: &Db, id: i64, me: &str, msg: Option<&str>) -> Result<()> {
    let t = db.get_task(id)?;
    match t.agent_state.as_deref() {
        None => bail!("CR-{id} has no agent (assign one with `cr assign {id}`)"),
        Some("running") => bail!("agent-{id} is already running"),
        _ => {}
    }
    db.set_agent_state(id, Some("idle"))?;
    db.add_comment(id, me, msg.unwrap_or("Continue where you left off."))?;
    ensure_watcher(db)?;
    Ok(())
}

/// Kill switch: stop every running agent and trigger command, and pause everything.
pub fn stop_all(db: &Db, me: &str) -> Result<usize> {
    db.meta_set("agents_paused", "1")?;
    let mut n = 0;
    for t in db.agent_tasks()? {
        if t.agent_state.as_deref() == Some("running") {
            stop(db, t.id, me)?;
            n += 1;
        }
    }
    for r in db.open_agent_runs()?.into_iter().filter(|r| r.kind == "test") {
        db.set_test_state(r.task, Some("stopped"))?;
        if let Some(pid) = r.pid {
            kill_group(pid);
            n += 1;
        }
    }
    for pid in db.open_trigger_pids()? {
        kill_group(pid);
        n += 1;
    }
    db.log(None, me, "agent", &format!("KILL SWITCH: stopped {n} process(es), all agents paused"), None)?;
    Ok(n)
}

/// Lift the kill switch; agents it stopped mid-run are resumed.
pub fn resume_all(db: &Db, me: &str) -> Result<usize> {
    db.meta_set("agents_paused", "0")?;
    let mut n = 0;
    for t in db.agent_tasks()? {
        if t.agent_state.as_deref() == Some("paused") {
            resume(db, t.id, me, None)?;
            n += 1;
        }
    }
    db.log(None, me, "agent", "kill switch lifted", None)?;
    ensure_watcher(db)?;
    Ok(n)
}

/// Open the ticket's session interactively (like /resume), then hand it back to detached mode.
pub fn open_chat(db: &Db, id: i64, stop: bool) -> Result<()> {
    let t = db.get_task(id)?;
    let session = t.session_id.clone().ok_or_else(|| anyhow!("CR-{id} has no agent session (assign one with `cr assign {id}`)"))?;
    if !valid_session(&session) {
        bail!("bad session id on CR-{id}");
    }
    let cwd = t.agent_cwd.clone().filter(|d| Path::new(d).is_dir()).ok_or_else(|| anyhow!("CR-{id}: agent folder is gone"))?;
    if t.agent_state.as_deref() == Some("running") {
        let pid = db.running_agent_pid(id)?;
        if !stop {
            bail!("agent-{id} is working right now. Wait for it to finish, or use `cr chat {id} --stop` to interrupt it");
        }
        if let Some(pid) = pid {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(pid as i32), libc::SIGTERM);
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
    let pending = db.unseen_comments(id)?;
    let prev_state = t.agent_state.clone();
    db.set_agent_state(id, Some("chatting"))?;
    db.mark_seen(id, db.max_comment_id(id)?)?;
    db.log(Some(id), "you", "agent", "chat opened", None)?;
    let mut cmd = Command::new(claude_bin());
    cmd.arg("--resume").arg(&session).current_dir(&cwd).env("CR_AGENT", t.agent.clone().unwrap_or_else(|| agent_name(id)));
    if !pending.is_empty() {
        let mut opener = format!("(The human opened a live chat on CR-{id}. New comments since your last run:)\n");
        for c in &pending {
            opener += &format!("[{}] {}\n", c.author, c.body.trim());
        }
        cmd.arg(opener);
    }
    let status = cmd.status();
    // Back to detached: anything said in the chat is already in the session.
    db.mark_seen(id, db.max_comment_id(id)?)?;
    let back = match prev_state.as_deref() {
        None => None,
        _ => Some("idle"),
    };
    db.set_agent_state(id, back)?;
    db.log(Some(id), "you", "agent", "chat closed", None)?;
    status.with_context(|| format!("running {}", claude_bin()))?;
    Ok(())
}
