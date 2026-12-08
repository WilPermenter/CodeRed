//! Trigger engine: `cr watch` follows the event log and launches commands (usually a
//! headless Claude Code agent) when a ticket enters a status.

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

pub const REVIEW_COMMAND: &str = "claude -p \"$CR_PROMPT\" --allowedTools \"Read,Grep,Glob,Bash\"";

pub fn render_prompt(tpl: &str, t: &Task) -> String {
    tpl.replace("{id}", &t.id.to_string())
        .replace("{project}", &t.project)
        .replace("{status}", &t.status)
        .replace("{epic}", t.epic.as_deref().unwrap_or("-"))
}

fn pid_alive(pid: i64) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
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
        eprintln!("⚡ Code Red watcher running: {enabled} trigger(s) enabled, max {max_parallel} parallel. Ctrl-C to stop.");
        eprintln!("   logs: {}", Db::home().join("runs").display());
    }
    let mut running: Vec<Running> = vec![];
    loop {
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

        let triggers: Vec<Trigger> = db.triggers()?.into_iter().filter(|t| t.enabled).collect();
        'events: for ev in db.events(None, None, None, Some(cursor), 200)? {
            let (Some(ns), Some(tid)) = (ev.new_status.clone(), ev.task_id) else {
                cursor = ev.id;
                continue;
            };
            for trg in triggers.iter().filter(|t| t.on_status == ns) {
                if trg.project.as_deref().map_or(false, |p| ev.project.as_deref() != Some(p)) {
                    continue;
                }
                if running.len() >= max_parallel {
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
