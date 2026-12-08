//! File references in tickets: find `src/db.rs:142`-style mentions in the body, comments and
//! linked commits, keep only files that really exist, and open them in the user's editor.

use crate::db::{Comment, Db, Link, Task};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, serde::Serialize)]
pub struct FileRef {
    /// Path as shown (relative to the ticket's folder when possible).
    pub path: String,
    pub abs: PathBuf,
    pub line: Option<u32>,
    pub col: Option<u32>,
    /// Where it was mentioned: "body", "agent-12", "commit 3f2a1b0".
    pub source: String,
}

impl FileRef {
    pub fn label(&self) -> String {
        match (self.line, self.col) {
            (Some(l), Some(c)) => format!("{}:{l}:{c}", self.path),
            (Some(l), None) => format!("{}:{l}", self.path),
            _ => self.path.clone(),
        }
    }
}

/// Folder a ticket's paths are relative to: its agent's worktree, else the project.
pub fn base_dir(db: &Db, t: &Task) -> Option<PathBuf> {
    t.agent_cwd
        .clone()
        .filter(|d| Path::new(d).is_dir())
        .or_else(|| db.project_path(&t.project).ok().flatten())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

fn git_lines(base: &Path, args: &[&str]) -> Vec<String> {
    Command::new("git")
        .arg("-C")
        .arg(base)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(String::from).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

/// Split "src/a.rs:12:5", "a.rs#L12", "a.rs:12-20" into (path, line, col).
fn split_location(tok: &str) -> (&str, Option<u32>, Option<u32>) {
    if let Some((p, l)) = tok.split_once("#L") {
        return (p, l.split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse().ok()), None);
    }
    let mut parts = tok.splitn(3, ':');
    let path = parts.next().unwrap_or(tok);
    let num = |s: Option<&str>| s.and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse().ok());
    let line = num(parts.next());
    let col = if line.is_some() { num(parts.next()) } else { None };
    (path, line, col)
}

fn looks_like_path(p: &str) -> bool {
    if p.len() < 3 || p.contains("://") || p.starts_with('-') || p.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return false;
    }
    let name = p.rsplit('/').next().unwrap_or(p);
    let has_ext = name.rsplit_once('.').map_or(false, |(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric()));
    // "e.g", "i.e": one-letter stem and extension with no directory is prose, not a file.
    let prose = !p.contains('/') && name.len() == 3 && name.as_bytes()[1] == b'.';
    !prose && (p.contains('/') || has_ext) && p.chars().all(|c| c.is_alphanumeric() || "/._-+@~".contains(c))
}

pub fn find(db: &Db, t: &Task, comments: &[Comment], links: &[Link]) -> Vec<FileRef> {
    let Some(base) = base_dir(db, t) else { return vec![] };
    let mut texts: Vec<(String, &str)> = vec![
        ("title".into(), t.title.as_str()),
        ("body".into(), t.body.as_str()),
        ("deploy notes".into(), t.deploy_notes.as_str()),
        ("test plan".into(), t.test_plan.as_str()),
    ];
    for c in comments {
        texts.push((c.author.clone(), c.body.as_str()));
    }
    let mut known: Option<Vec<String>> = None; // git ls-files, loaded lazily
    let mut out: Vec<FileRef> = vec![];
    let push = |out: &mut Vec<FileRef>, rel: String, abs: PathBuf, line, col, source: &str| {
        if !out.iter().any(|r| r.abs == abs && r.line == line) {
            // A bare mention is redundant once the same file is known with a line number.
            if line.is_some() {
                out.retain(|r| !(r.abs == abs && r.line.is_none()));
            } else if out.iter().any(|r| r.abs == abs) {
                return;
            }
            out.push(FileRef { path: rel, abs, line, col, source: source.to_string() });
        }
    };
    for (source, text) in &texts {
        for raw in text.split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '(' || c == ')' || c == '`' || c == '"' || c == '\'' || c == '[' || c == ']' || c == '<' || c == '>') {
            let tok = raw.trim_matches(|c: char| c == '.' || c == ':' || c == '*' || c == '!' || c == '?');
            let (p, line, col) = split_location(tok);
            let p = p.trim_start_matches("./");
            if !looks_like_path(p) {
                continue;
            }
            let expanded = if let Some(rest) = p.strip_prefix("~/") { std::env::var("HOME").map(|h| format!("{h}/{rest}")).unwrap_or_default() } else { p.to_string() };
            let direct = if expanded.starts_with('/') { PathBuf::from(&expanded) } else { base.join(&expanded) };
            if direct.is_file() {
                let rel = direct.strip_prefix(&base).map(|r| r.to_string_lossy().to_string()).unwrap_or_else(|_| expanded.clone());
                push(&mut out, rel, direct, line, col, source);
                continue;
            }
            // "db.rs" or "tui/ui.rs": match the end of a tracked file's path, if unambiguous.
            let files = known.get_or_insert_with(|| git_lines(&base, &["ls-files"]));
            let suffix = format!("/{p}");
            let hits: Vec<&String> = files.iter().filter(|f| f.as_str() == p || f.ends_with(&suffix)).collect();
            if hits.len() == 1 {
                let rel = hits[0].clone();
                push(&mut out, rel.clone(), base.join(&rel), line, col, source);
            }
        }
    }
    for (p, excluded) in db.sql_entries(t.id).unwrap_or_default() {
        let abs = if p.starts_with('/') { PathBuf::from(&p) } else { base.join(&p) };
        if !excluded && abs.is_file() {
            let rel = abs.strip_prefix(&base).map(|r| r.to_string_lossy().to_string()).unwrap_or_else(|_| p.clone());
            push(&mut out, rel, abs, None, None, "sql");
        }
    }
    let mut commits: Vec<String> = links.iter().filter(|l| l.kind == "commit").map(|l| l.reference.clone()).collect();
    if let Ok(found) = crate::ship::ticket_commits(db, t, &base.to_string_lossy()) {
        for h in found {
            if !commits.contains(&h) {
                commits.push(h);
            }
        }
    }
    for hash in &commits {
        let short: String = hash.chars().take(7).collect();
        for f in git_lines(&base, &["show", "--name-only", "--format=", hash]).into_iter().take(25) {
            let abs = base.join(&f);
            if abs.is_file() {
                push(&mut out, f, abs, None, None, &format!("commit {short}"));
            }
        }
    }
    out
}

pub fn editor() -> String {
    ["CR_EDITOR", "VISUAL", "EDITOR"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "hx".into())
}

/// Open a file at its line, in the foreground. The caller owns the terminal state.
pub fn open(r: &FileRef, base: Option<&Path>) -> Result<()> {
    let ed = editor();
    let mut words = ed.split_whitespace();
    let bin = words.next().unwrap_or("hx").to_string();
    let extra: Vec<String> = words.map(String::from).collect();
    let name = Path::new(&bin).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let file = r.abs.to_string_lossy().to_string();
    let mut args = extra;
    match (name.as_str(), r.line) {
        ("hx" | "helix" | "kak" | "micro", Some(l)) => args.push(format!("{file}:{l}{}", r.col.map(|c| format!(":{c}")).unwrap_or_default())),
        ("code" | "code-insiders" | "cursor" | "zed" | "subl", Some(l)) => {
            if matches!(name.as_str(), "code" | "code-insiders" | "cursor") {
                args.push("-g".into());
            }
            args.push(format!("{file}:{l}{}", r.col.map(|c| format!(":{c}")).unwrap_or_default()));
        }
        (_, Some(l)) => {
            args.push(format!("+{l}")); // vim, nvim, nano, emacs, …
            args.push(file);
        }
        (_, None) => args.push(file),
    }
    let mut cmd = Command::new(&bin);
    cmd.args(&args);
    if let Some(b) = base {
        cmd.current_dir(b);
    }
    cmd.status().with_context(|| format!("couldn't run editor '{bin}' (set $CR_EDITOR or $EDITOR)"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locations_and_path_shapes() {
        assert_eq!(split_location("src/db.rs:142:7"), ("src/db.rs", Some(142), Some(7)));
        assert_eq!(split_location("a.rs#L20-30"), ("a.rs", Some(20), None));
        assert_eq!(split_location("a.rs:12-20"), ("a.rs", Some(12), None));
        assert!(looks_like_path("src/db.rs"));
        assert!(looks_like_path("Cargo.toml"));
        assert!(!looks_like_path("e.g"));
        assert!(!looks_like_path("https://x.io/a.rs"));
        assert!(!looks_like_path("1.2.3"));
        assert!(!looks_like_path("hello"));
    }
}
