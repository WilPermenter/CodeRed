//! Review and shipping: diff a ticket's work, approve it (merging a worktree branch if the agent
//! used one), and push in batches when the human decides. Agents never push.

use crate::db::{Db, Task};
use anyhow::{anyhow, bail, Result};
use std::path::Path;
use std::process::{Command, Stdio};

fn git(dir: &str, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).output()?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn repo(db: &Db, t: &Task) -> Result<String> {
    db.project_path(&t.project)?
        .filter(|p| Path::new(p).is_dir())
        .ok_or_else(|| anyhow!("project {} has no folder on record", t.project))
}

/// The agent's separate worktree, if it used one.
fn worktree(t: &Task, repo: &str) -> Option<String> {
    t.agent_cwd.clone().filter(|c| c != repo && Path::new(c).is_dir())
}

// ----- push policy -----

pub fn policy(db: &Db, project: &str) -> String {
    db.meta_get(&format!("push_policy:{project}")).ok().flatten().unwrap_or_else(|| "manual".into())
}

pub fn set_policy(db: &Db, project: &str, p: &str) -> Result<()> {
    if !matches!(p, "manual" | "on-approve") {
        bail!("push policy is manual or on-approve");
    }
    db.meta_set(&format!("push_policy:{project}"), p)
}

/// Commits on the current branch not yet on its upstream: (count, branch). None without an upstream.
pub fn unpushed(repo: &str) -> Option<(usize, String)> {
    let n = git(repo, &["rev-list", "--count", "@{u}..HEAD"]).ok()?.parse().ok()?;
    let branch = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    Some((n, branch))
}

/// One push of everything waiting. Runs in the foreground so credential prompts work.
pub fn push(repo: &str) -> Result<String> {
    let (n, branch) = unpushed(repo).ok_or_else(|| anyhow!("this branch has no upstream to push to"))?;
    if n == 0 {
        return Ok(format!("nothing to push on {branch}"));
    }
    let status = Command::new("git").arg("-C").arg(repo).arg("push").status()?;
    if !status.success() {
        bail!("git push failed on {branch}");
    }
    Ok(format!("pushed {n} commit(s) on {branch}"))
}

// ----- diff -----

/// A `git` command that pages the ticket's changes: the worktree branch against the main
/// checkout, or the commits that mention the ticket.
pub fn diff_command(db: &Db, t: &Task) -> Result<Command> {
    let repo = repo(db, t)?;
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(&repo).arg("-p");
    if let Some(wt) = worktree(t, &repo) {
        let branch = git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        cmd.args(["diff", "--stat", "-p", &format!("HEAD...{branch}")]);
        return Ok(cmd);
    }
    let hashes = ticket_commits(db, t, &repo)?;
    let tag = format!("CR-{}", t.id);
    if hashes.is_empty() {
        bail!("no commits for CR-{} yet (none linked, none mention {tag})", t.id);
    }
    // Oldest first, so it reads like a story.
    let mut args: Vec<&str> = vec!["rev-list", "--no-walk=sorted", "--reverse"];
    args.extend(hashes.iter().map(String::as_str));
    let ordered: Vec<String> = git(&repo, &args).map(|o| o.lines().map(String::from).collect()).unwrap_or_else(|_| hashes.clone());
    cmd.args(["show", "--stat", "-p"]).args(ordered);
    Ok(cmd)
}

/// Commits for a ticket: linked ones plus any whose message references it (no hook needed).
pub fn ticket_commits(db: &Db, t: &Task, repo: &str) -> Result<Vec<String>> {
    let mut hashes: Vec<String> = db.links(t.id)?.into_iter().filter(|l| l.kind == "commit").map(|l| l.reference).collect();
    let tag = format!("CR-{}", t.id);
    let log = git(repo, &["log", "--all", "--format=%H%x00%s%x00%b%x1e", &format!("--grep={tag}")]).unwrap_or_default();
    for entry in log.split('\x1e') {
        let mut parts = entry.trim().splitn(2, '\0');
        let (Some(hash), Some(msg)) = (parts.next(), parts.next()) else { continue };
        // --grep CR-1 also matches CR-12: keep exact references only.
        if crate::git::refs_in_message(msg).iter().any(|(id, _)| *id == t.id) && !hashes.iter().any(|h| h == hash) {
            hashes.push(hash.to_string());
        }
    }
    Ok(hashes)
}

// ----- approve -----

pub fn approve(db: &Db, id: i64, me: &str, note: Option<&str>) -> Result<String> {
    let t = db.get_task(id)?;
    if t.agent_state.as_deref() == Some("running") {
        bail!("agent-{id} is still working. Wait for it, or stop it with K first");
    }
    let repo = repo(db, &t)?;
    let mut msgs = vec![format!("CR-{id} approved")];
    if let Some(wt) = worktree(&t, &repo) {
        if !git(&wt, &["status", "--porcelain"])?.is_empty() {
            bail!("the agent's worktree has uncommitted changes ({wt}). Ask it to commit, or commit them yourself");
        }
        let branch = git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        if let Err(e) = git(&repo, &["merge", "--no-edit", &branch]) {
            let _ = git(&repo, &["merge", "--abort"]);
            bail!("merging {branch} hit a problem, so nothing was changed: {e}");
        }
        msgs.push(format!("merged {branch}"));
        if git(&repo, &["worktree", "remove", &wt]).is_ok() {
            let _ = git(&repo, &["branch", "-d", &branch]);
            msgs.push("cleaned up its worktree".into());
        }
    }
    db.tx(|| {
        db.add_comment(id, me, &match note {
            Some(n) if !n.trim().is_empty() => format!("✅ Approved: {}", n.trim()),
            _ => "✅ Approved".into(),
        })?;
        db.set_status(id, "done", me)?;
        if t.agent_state.is_some() {
            db.unassign_agent(id, me)?;
        }
        Ok(())
    })?;
    let rel = db.open_release()?;
    db.release_add(id, rel.id, me)?;
    msgs.push(format!("→ release {}", rel.name));
    if policy(db, &t.project) == "on-approve" {
        msgs.push(push(&repo)?);
    } else if let Some((n, branch)) = unpushed(&repo).filter(|(n, _)| *n > 0) {
        msgs.push(format!("↑{n} on {branch} waiting to push"));
    }
    Ok(msgs.join(" · "))
}
