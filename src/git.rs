//! Git integration: project auto-detection, commit-linking hook.

use crate::db::Db;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: Option<&Path>, args: &[&str]) -> Option<String> {
    let mut c = Command::new("git");
    if let Some(d) = dir {
        c.current_dir(d);
    }
    let out = c.args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Root of the main repository (worktrees resolve to the repo they belong to).
pub fn repo_root() -> Option<PathBuf> {
    if let Some(common) = git(None, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) {
        let p = PathBuf::from(common);
        if p.file_name().map_or(false, |n| n == ".git") {
            return p.parent().map(Path::to_path_buf);
        }
    }
    git(None, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// Project for the current directory: (name, path). Registers it on first sight.
pub fn detect_project(db: &Db) -> Result<Option<String>> {
    let Some(root) = repo_root() else { return Ok(None) };
    let path = root.to_string_lossy().to_string();
    if let Some(name) = db.project_by_path(&path)? {
        return Ok(Some(name));
    }
    let base = root.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "repo".into());
    let mut name = base.clone();
    // Same folder name in two places? Disambiguate instead of merging.
    if let Some(existing) = db.project_path(&name)? {
        if existing != path {
            let parent = root.parent().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string());
            name = format!("{}-{}", parent.unwrap_or_else(|| "other".into()), base);
        }
    }
    db.ensure_project(&name, Some(&path))?;
    Ok(Some(name))
}

const HOOK_MARK: &str = "# codered: link commits to tickets";

pub fn install_hook() -> Result<PathBuf> {
    let hooks = git(None, &["rev-parse", "--path-format=absolute", "--git-path", "hooks"])
        .context("not inside a git repository")?;
    let dir = PathBuf::from(hooks);
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("post-commit");
    let exe = crate::agent::self_exe().to_string_lossy().to_string();
    let line = format!("{HOOK_MARK}\n\"{exe}\" git-hook post-commit >/dev/null 2>&1 || cr git-hook post-commit >/dev/null 2>&1 || true\n");
    let existing = std::fs::read_to_string(&file).unwrap_or_default();
    if existing.contains(HOOK_MARK) {
        return Ok(file);
    }
    let content = if existing.trim().is_empty() {
        format!("#!/bin/sh\n{line}")
    } else {
        format!("{}\n{line}", existing.trim_end())
    };
    std::fs::write(&file, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(file)
}

/// Ticket references in a commit message: (id, closes?)
pub fn refs_in_message(msg: &str) -> Vec<(i64, bool)> {
    const CLOSERS: &[&str] = &["fix", "fixes", "fixed", "close", "closes", "closed", "resolve", "resolves", "resolved", "done"];
    let mut out: Vec<(i64, bool)> = vec![];
    let mut prev = String::new();
    for w in msg.split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')' || c == '[' || c == ']') {
        let clean = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        if clean.len() > 3 && clean[..3].eq_ignore_ascii_case("cr-") {
            if let Ok(id) = clean[3..].parse::<i64>() {
                let closes = CLOSERS.contains(&prev.as_str());
                match out.iter_mut().find(|(i, _)| *i == id) {
                    Some(e) => e.1 |= closes,
                    None => out.push((id, closes)),
                }
                continue; // "fixes CR-1, CR-2" closes both
            }
        }
        if !clean.is_empty() {
            prev = clean.to_lowercase().trim_end_matches(':').to_string();
        }
    }
    out
}

pub fn handle_post_commit(db: &Db) -> Result<Vec<String>> {
    let Some(info) = git(None, &["log", "-1", "--format=%H%x00%an%x00%s%x00%b"]) else {
        bail!("could not read HEAD commit")
    };
    let mut parts = info.splitn(4, '\0');
    let (hash, author, subject, body) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or("git"),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    let mut notes = vec![];
    for (id, closes) in refs_in_message(&format!("{subject}\n{body}")) {
        if db.get_task(id).is_err() {
            continue;
        }
        let actor = format!("git:{author}");
        if db.add_link(id, "commit", hash, subject, &actor)? {
            notes.push(format!("linked {} to CR-{id}", &hash[..7.min(hash.len())]));
        }
        if closes {
            db.set_status(id, "done", &actor)?;
            notes.push(format!("closed CR-{id}"));
        }
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finds_refs_and_closers() {
        let r = refs_in_message("Fixes CR-12, CR-13: token race\n\nsee cr-40 also (CR-12)");
        assert_eq!(r, vec![(12, true), (13, true), (40, false)]);
        assert_eq!(refs_in_message("CR-7 wip"), vec![(7, false)]);
        assert_eq!(refs_in_message("closes: CR-9"), vec![(9, true)]);
    }
}
