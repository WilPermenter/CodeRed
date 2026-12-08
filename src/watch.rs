//! Trigger engine: `cr watch` follows the event log and launches commands (usually a
//! headless Claude Code agent) when a ticket enters a status.

use crate::agent;
use crate::tester;
use crate::db::{Db, Task, Trigger};
use anyhow::Result;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub const REVIEW_PROMPT: &str = "You are the automated reviewer for Code Red ticket CR-{id} (project {project}). \
The ticket was just moved to review. Your identity is $CR_AGENT; Code Red's `cr` CLI is on PATH.
1. Run `cr show {id}` to read the ticket, its comments and linked commits.
2. Find the changes: linked commits (`git show <hash>`), `git log --all --grep 'CR-{id}'`, or the working-tree diff.
3. Review them against what the ticket asks for: correctness, edge cases, error handling, missing tests.
4. Build and run the project's tests if it has any. Report exact failures.
5. Do NOT modify code or commit. You only report.
6. Post the review as one comment: `cr comment {id} -` with the text on stdin. First line: PASS or CHANGES NEEDED. Then specifics with file:line references.
7. If PASS run `cr done {id}`. If changes are needed run `cr mv {id} todo`.";

pub const REVIEW_COMMAND: &str = "claude -p \"$CR_PROMPT\" --allowedTools \"Read,Grep,Glob,Bash\" --disallowedTools \"Bash(git push:*)\"";

pub fn render_prompt(tpl: &str, t: &Task) -> String {
    tpl.replace("{id}", &t.id.to_string())
        .replace("{project}", &t.project)
        .replace("{status}", &t.status)
        .replace("{epic}", t.epic.as_deref().unwrap_or("-"))
}

/// Is the process still running? A zombie (exited, not yet reaped) counts as gone.
fn pid_alive(pid: i64) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // Format: "pid (comm) S ...": the state follows the last ')'.
        Ok(stat) => stat.rsplit_once(')').map_or(true, |(_, rest)| !rest.trim_start().starts_with(['Z', 'X'])),
        Err(_) => false,
    }
}

/// Has a run we only know by pid finished? After the watcher re-execs itself, the agents it
/// started are still its children: reap them (otherwise they stay zombies forever) and keep
/// their exit code. `None` = still running.
fn reap_pid(pid: i64) -> Option<Option<i32>> {
    #[cfg(unix)]
    {
        let mut status = 0;
        if unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) } == pid as libc::pid_t {
            return Some(libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status)));
        }
    }
    (!pid_alive(pid)).then_some(None)
}

enum Handle {
    Child(Child),
    Pid(i64),
}

struct AgentRun {
    run: i64,
    task: i64,
    handle: Handle,
    out: Option<String>,
    log: Option<String>,
    kind: String,
}

struct Running {
    run: i64,
    task: i64,
    name: String,
    child: Child,
}

pub fn spawn(db: &Db, trg: &Trigger, task: &Task, run: i64) -> Result<Child> {
    let logs = Db::home().join("runs");
    std::fs::create_dir_all(&logs)?;
    let log_path = logs.join(format!("CR-{}-{}-{}.log", task.id, crate::db::slug(&trg.name), run));
    let mut f = std::fs::File::create(&log_path)?;
    let prompt = render_prompt(&trg.prompt, task);
    writeln!(f, "# trigger: {} (on {})\n# task: CR-{} {}\n# command: {}\n# prompt:\n{}\n# ---- output ----", trg.name, trg.on_status, task.id, task.title, trg.command, prompt)?;
    let dir = db.project_path(&task.project)?.filter(|p| std::path::Path::new(p).is_dir()).unwrap_or_else(|| ".".into());
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&trg.command)
        .current_dir(&dir)
        .env("CR_TASK_ID", task.id.to_string())
        .env("CR_TASK_TITLE", &task.title)
        .env("CR_PROJECT", &task.project)
        .env("CR_STATUS", &task.status)
        .env("CR_PROMPT", &prompt)
        .env("CR_AGENT", format!("{}-bot", crate::db::slug(&trg.name)))
        .stdin(Stdio::null())
        .stdout(f.try_clone()?)
        .stderr(f);
    #[cfg(unix)]
    {
        // Own process group: Ctrl-C on the watcher doesn't kill agents mid-review.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn()?;
    db.update_run(run, Some(child.id()), Some(&log_path.to_string_lossy()), None, false)?;
    Ok(child)
}

pub fn run(db: &Db, max_parallel: usize, quiet: bool) -> Result<()> {
    // Runs left over from a previous watcher whose process is gone: close them out.
    for r in db.runs(500)? {
        if r.finished_at.is_none() && r.pid.map_or(true, |p| !pid_alive(p)) {
            db.update_run(r.id, None, None, None, true)?;
        }
    }
    let mut cursor: i64 = match db.meta_get("watch_cursor")?.and_then(|c| c.parse().ok()) {
        Some(c) => c,
        None => db.max_event_id()?,
    };
    let enabled = db.triggers()?.iter().filter(|t| t.enabled).count();
    if !quiet {
        eprintln!("⚡ Code Red watcher running: {enabled} trigger(s), detached agents on, max {max_parallel} parallel. Ctrl-C to stop.");
        eprintln!("   logs: {}", Db::home().join("runs").display());
    }
    let mut running: Vec<Running> = vec![];
    let mut agents: Vec<AgentRun> = vec![];
    // Agent runs from a previous watcher: adopt live ones, settle finished ones.
    for r in db.open_agent_runs()? {
        let done = r.pid.map_or(Some(None), reap_pid);
        match (done, r.pid) {
            (None, Some(p)) => agents.push(AgentRun { run: r.id, task: r.task, handle: Handle::Pid(p), out: r.out, log: r.log, kind: r.kind }),
            (code, _) if r.kind == "test" => tester::finish(db, r.id, r.task, code.flatten(), r.out.as_deref(), r.log.as_deref())?,
            (code, _) => agent::finish_run(db, r.id, r.task, code.flatten(), r.out.as_deref(), r.log.as_deref())?,
        }
    }
    let human = std::env::var("USER").unwrap_or_default();
    let exe = std::env::current_exe().ok();
    let exe_mtime = |e: &Option<std::path::PathBuf>| e.as_ref().and_then(|p| std::fs::metadata(p).ok()).and_then(|m| m.modified().ok());
    let started_mtime = exe_mtime(&exe);
    loop {
        // `cr` was reinstalled: re-exec so the watcher never runs stale code. Agents keep running
        // (own process groups) and the new process adopts them from the database.
        #[cfg(unix)]
        if started_mtime.is_some() && exe_mtime(&exe) != started_mtime && running.is_empty() {
            use std::os::unix::process::CommandExt;
            if !quiet {
                eprintln!("↻ cr was updated, restarting the watcher");
            }
            let args: Vec<String> = std::env::args().skip(1).collect();
            let err = Command::new(exe.as_ref().unwrap()).args(&args).exec();
            eprintln!("watcher restart failed: {err}");
        }
        db.meta_set("watch_heartbeat", &chrono::Utc::now().timestamp().to_string())?;

        // Reap finished runs.
        let mut i = 0;
        while i < running.len() {
            if let Some(status) = running[i].child.try_wait()? {
                let r = running.remove(i);
                let code = status.code();
                db.update_run(r.run, None, None, code, true)?;
                db.log(Some(r.task), "watcher", "trigger", &format!("{} finished (exit {})", r.name, code.map_or("?".into(), |c| c.to_string())), None)?;
                if !quiet {
                    eprintln!("✓ {} on CR-{} finished (exit {:?})", r.name, r.task, code);
                }
            } else {
                i += 1;
            }
        }

        // Reap agent runs and post their replies.
        let mut i = 0;
        while i < agents.len() {
            let done: Option<Option<i32>> = match &mut agents[i].handle {
                Handle::Child(c) => c.try_wait()?.map(|s| s.code()),
                Handle::Pid(p) => reap_pid(*p),
            };
            if let Some(code) = done {
                let a = agents.remove(i);
                if a.kind == "test" {
                    tester::finish(db, a.run, a.task, code, a.out.as_deref(), a.log.as_deref())?;
                } else {
                    agent::finish_run(db, a.run, a.task, code, a.out.as_deref(), a.log.as_deref())?;
                }
                if !quiet {
                    eprintln!("✓ {} on CR-{} finished (exit {:?})", if a.kind == "test" { "test agent" } else { "agent" }, a.task, code);
                }
            } else {
                i += 1;
            }
        }

        // Agents with something new to do. Only unseen comments are sent, batched.
        let paused = agent::paused(db);
        for t in if paused { vec![] } else { db.agent_tasks()? } {
            if running.len() + agents.len() >= max_parallel {
                break;
            }
            let state = t.agent_state.clone().unwrap_or_default();
            let (prompt, upto, first) = match state.as_str() {
                "queued" => (agent::first_prompt(&t, &db.agent_extra(t.id)?), 0, true),
                "idle" | "needs_you" | "chat_requested" => {
                    let pending = db.unseen_comments(t.id)?;
                    let Some(newest) = pending.last() else { continue };
                    let age = chrono::DateTime::parse_from_rfc3339(&newest.created_at)
                        .map(|d| chrono::Utc::now().timestamp() - d.timestamp())
                        .unwrap_or(i64::MAX);
                    if age < agent::DEBOUNCE_SECS {
                        continue; // more may be coming; send them together
                    }
                    let label = |a: &str| if a == human { "human".to_string() } else { a.to_string() };
                    (agent::resume_prompt(&t, &pending, label), newest.id, false)
                }
                _ => continue,
            };
            if !db.begin_agent_run(t.id, &state, upto)? {
                continue; // another watcher took it
            }
            match agent::spawn_run(db, &t, &prompt, first) {
                Ok(sp) => {
                    if !quiet {
                        eprintln!("▶ agent-{} {} (pid {})", t.id, if first { "started" } else { "resumed" }, sp.child.id());
                    }
                    let (out, log) = db.open_agent_runs()?.into_iter().find(|r| r.id == sp.run).map(|r| (r.out, r.log)).unwrap_or_default();
                    agents.push(AgentRun { run: sp.run, task: sp.task, handle: Handle::Child(sp.child), out, log, kind: "agent".into() });
                }
                Err(e) => {
                    db.set_agent_state(t.id, Some("needs_you"))?;
                    db.add_comment(t.id, &t.agent.clone().unwrap_or_else(|| agent::agent_name(t.id)), &format!("⚠ couldn't start: {e:#}"))?;
                }
            }
        }

        // Testing agents the human kicked off.
        for t in if paused { vec![] } else { db.tasks_with_test_state("queued")? } {
            if running.len() + agents.len() >= max_parallel {
                break;
            }
            if !db.begin_test_run(t.id)? {
                continue;
            }
            match tester::spawn(db, &t) {
                Ok(sp) => {
                    if !quiet {
                        eprintln!("🧪 test agent on CR-{} (pid {})", t.id, sp.child.id());
                    }
                    let (out, log) = db.open_agent_runs()?.into_iter().find(|r| r.id == sp.run).map(|r| (r.out, r.log)).unwrap_or_default();
                    agents.push(AgentRun { run: sp.run, task: sp.task, handle: Handle::Child(sp.child), out, log, kind: "test".into() });
                }
                Err(e) => {
                    db.set_test_state(t.id, Some("blocked"))?;
                    db.add_comment(t.id, &tester::tester_name(t.id), &format!("🧪 BLOCKED: couldn't start the test agent: {e:#}"))?;
                }
            }
        }

        let triggers: Vec<Trigger> = db.triggers()?.into_iter().filter(|t| t.enabled).collect();
        if paused {
            cursor = db.max_event_id()?; // kill switch on: status changes don't fire triggers
        }
        'events: for ev in db.events(None, None, None, Some(cursor), 200)? {
            let (Some(ns), Some(tid)) = (ev.new_status.clone(), ev.task_id) else {
                cursor = ev.id;
                continue;
            };
            for trg in triggers.iter().filter(|t| t.on_status == ns) {
                if trg.project.as_deref().map_or(false, |p| ev.project.as_deref() != Some(p)) {
                    continue;
                }
                if running.len() + agents.len() >= max_parallel {
                    break 'events; // retry this event next tick
                }
                let Ok(task) = db.get_task(tid) else { continue };
                if task.status != ns {
                    continue; // already moved on
                }
                if task.tags.iter().any(|t| t == "manual" || t == "noauto") {
                    continue;
                }
                let Some(run) = db.reserve_run(trg.id, ev.id, tid)? else { continue };
                match spawn(db, trg, &task, run) {
                    Ok(child) => {
                        db.log(Some(tid), "watcher", "trigger", &format!("{} started", trg.name), None)?;
                        if !quiet {
                            eprintln!("▶ {} on CR-{} {} (pid {})", trg.name, tid, task.title, child.id());
                        }
                        running.push(Running { run, task: tid, name: trg.name.clone(), child });
                    }
                    Err(e) => {
                        db.update_run(run, None, None, Some(-1), true)?;
                        db.log(Some(tid), "watcher", "trigger", &format!("{} failed to start: {e}", trg.name), None)?;
                        eprintln!("✗ {} on CR-{}: {e}", trg.name, tid);
                    }
                }
            }
            cursor = ev.id;
        }
        db.meta_set("watch_cursor", &cursor.to_string())?;
        std::thread::sleep(Duration::from_millis(1000));
    }
}

/// Is a watcher alive (heartbeat in the last 10s)?
pub fn watcher_alive(db: &Db) -> bool {
    db.meta_get("watch_heartbeat")
        .ok()
        .flatten()
        .and_then(|h| h.parse::<i64>().ok())
        .map_or(false, |h| chrono::Utc::now().timestamp() - h < 10)
}

#[cfg(test)]
mod reap_tests {
    use super::*;

    #[test]
    fn adopted_child_is_reaped_not_left_as_a_zombie() {
        // A child we only know by pid (as after a watcher re-exec) that has exited.
        let pid = Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap().id() as i64;
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!pid_alive(pid), "an exited, unreaped child (zombie) must not count as running");
        assert_eq!(reap_pid(pid), Some(Some(3)));
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists(), "the zombie is gone");
    }

    #[test]
    fn running_process_is_alive() {
        let mut c = Command::new("sleep").arg("5").spawn().unwrap();
        let pid = c.id() as i64;
        assert!(pid_alive(pid));
        assert_eq!(reap_pid(pid), None);
        c.kill().unwrap();
        c.wait().unwrap();
    }
}
