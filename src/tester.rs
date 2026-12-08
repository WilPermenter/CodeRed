//! Testing agents: after the human has looked over a ticket's change and its test plan, a fresh
//! headless agent carries the plan out (unit tests, Playwright UI scenarios) and reports
//! PASS / FAIL / BLOCKED on the ticket. It may add tests; it never changes app code or pushes.

use crate::agent::{self, Spawned};
use crate::db::{Db, Task};
use anyhow::{anyhow, bail, Result};
use std::path::Path;
use std::process::{Command, Stdio};

const PROMPT: &str = "You are the Code Red test agent for ticket CR-{id} (project {project}). \
The human reviewed the change and the test plan below and wants it validated. `cr` already knows your identity.

TEST PLAN
{plan}
{extra}
How to work:
1. `cr show {id}` for context. See the change with `cr diff {id}`.
2. Carry out every item in the plan. Run the relevant unit tests with the project's own tooling. For UI scenarios use Playwright, \
following the repo's existing config and test folder: run headless, and start a dev server only if the Playwright config doesn't already.
3. Where the plan calls for tests that don't exist yet, add them in the repo's style and commit them with \"CR-{id}: tests\" in the message.
4. Do NOT change application code. If something fails, report it; don't fix it. Never `git push`.

Your final message is posted to the ticket. Its first line must be exactly PASS, FAIL or BLOCKED (BLOCKED = you couldn't run the tests). \
Then go through each plan item with ✓ or ✗ and the evidence: commands you ran, failures with file:line, and paths to any Playwright traces or screenshots.";

pub fn tester_name(id: i64) -> String {
    format!("tester-{id}")
}

/// Queue a testing agent for a ticket. The watcher starts it.
pub fn queue(db: &Db, id: i64, extra: Option<&str>, me: &str) -> Result<bool> {
    let t = db.get_task(id)?;
    if t.test_plan.trim().is_empty() {
        bail!("CR-{id} has no test plan yet. Write one (T on the board, or `cr testplan {id} -`) or ask its agent to");
    }
    if matches!(t.test_state.as_deref(), Some("queued") | Some("running")) {
        bail!("a test run for CR-{id} is already {}", t.test_state.unwrap());
    }
    db.meta_set(&format!("test_extra:{id}"), extra.unwrap_or(""))?;
    db.set_test_state(id, Some("queued"))?;
    db.log(Some(id), me, "test", "testing agent queued", None)?;
    agent::ensure_watcher(db)
}

/// Where the change lives: the dev agent's worktree if it still exists, else the project.
fn workdir(db: &Db, t: &Task) -> Result<String> {
    if let Some(wt) = t.agent_cwd.clone().filter(|d| Path::new(d).is_dir()) {
        return Ok(wt);
    }
    db.project_path(&t.project)?
        .filter(|p| Path::new(p).is_dir())
        .ok_or_else(|| anyhow!("project {} has no folder on record", t.project))
}

pub fn spawn(db: &Db, t: &Task) -> Result<Spawned> {
    let cwd = workdir(db, t)?;
    let extra = db.meta_get(&format!("test_extra:{}", t.id))?.filter(|e| !e.trim().is_empty());
    let prompt = PROMPT
        .replace("{id}", &t.id.to_string())
        .replace("{project}", &t.project)
        .replace("{plan}", t.test_plan.trim())
        .replace("{extra}", &extra.map(|e| format!("\nExtra instructions from the human:\n{}\n", e.trim())).unwrap_or_default());
    let run = db.add_agent_run(t.id, "-", "test")?;
    let dir = Db::home().join("runs");
    std::fs::create_dir_all(&dir)?;
    let out_path = dir.join(format!("CR-{}-test-{run}.json", t.id));
    let log_path = dir.join(format!("CR-{}-test-{run}.log", t.id));
    let command = format!("{} -p \"$CR_PROMPT\" --output-format json --no-session-persistence {}", agent::claude_bin(), agent::flags(db));
    {
        use std::io::Write;
        let mut l = std::fs::File::create(&log_path)?;
        writeln!(l, "# CR-{} test run {run}\n# cwd: {cwd}\n# command: {command}\n# prompt:\n{prompt}\n# ---- stderr ----", t.id)?;
    }
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&command)
        .current_dir(&cwd)
        .env("CR_PROMPT", &prompt)
        .env("CR_AGENT", tester_name(t.id))
        .env("CR_TASK_ID", t.id.to_string())
        .env("CR_PROJECT", &t.project)
        .env("GIT_PAGER", "cat")
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&out_path)?)
        .stderr(std::fs::OpenOptions::new().append(true).open(&log_path)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn()?;
    db.update_agent_run(run, Some(child.id()), Some(&out_path.to_string_lossy()), Some(&log_path.to_string_lossy()), None, false)?;
    db.log(Some(t.id), "watcher", "test", "testing agent started", None)?;
    Ok(Spawned { run, task: t.id, child })
}

/// Verdict from the report's first line.
pub fn verdict(report: &str) -> &'static str {
    let first = report.trim_start().lines().next().unwrap_or("").trim().trim_matches(|c: char| !c.is_alphanumeric()).to_uppercase();
    if first.starts_with("PASS") {
        "pass"
    } else if first.starts_with("FAIL") {
        "fail"
    } else {
        "blocked"
    }
}

pub fn finish(db: &Db, run: i64, task: i64, exit: Option<i32>, out: Option<&str>, log: Option<&str>) -> Result<()> {
    db.update_agent_run(run, None, None, None, exit, true)?;
    let t = db.get_task(task)?;
    let raw = out.and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let parsed: Option<serde_json::Value> = serde_json::from_str(raw.trim()).ok();
    let report = parsed.as_ref().and_then(|v| v.get("result")).and_then(|r| r.as_str()).unwrap_or("").trim().to_string();
    if t.test_state.as_deref() == Some("stopped") {
        if !report.is_empty() {
            db.add_comment(task, &tester_name(task), &format!("🧪 (stopped) {report}"))?;
        }
        return Ok(());
    }
    let (state, body) = if report.is_empty() {
        let tail = log.and_then(|p| std::fs::read_to_string(p).ok()).map(|l| l.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")).unwrap_or_default();
        ("blocked", format!("BLOCKED: the test agent exited without a report (exit {}).\n{}", exit.map_or("?".into(), |c| c.to_string()), tail.trim()))
    } else {
        (verdict(&report), report)
    };
    let body: String = if body.chars().count() > 6000 { format!("{}…", body.chars().take(6000).collect::<String>()) } else { body };
    db.add_comment(task, &tester_name(task), &format!("🧪 {body}"))?;
    db.set_test_state(task, Some(state))?;
    db.log(Some(task), &tester_name(task), "test", &format!("result: {}", state.to_uppercase()), None)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn verdicts() {
        assert_eq!(super::verdict("PASS\n- ✓ unit"), "pass");
        assert_eq!(super::verdict("**FAIL**: login"), "fail");
        assert_eq!(super::verdict("I could not start the server"), "blocked");
    }
}
