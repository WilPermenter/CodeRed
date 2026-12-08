//! Releases: approved tickets collect into the next release. Building it gathers every ticket's
//! SQL into one master script and writes a deploy runbook (SQL first, then push each repo).

use crate::db::{Db, Release, Task};
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

pub struct Script {
    pub task: i64,
    pub path: PathBuf,
    /// Shown path, relative to the ticket's repo.
    pub label: String,
}

pub struct Plan {
    pub release: Release,
    pub tasks: Vec<Task>,
    pub scripts: Vec<Script>,
    pub warnings: Vec<String>,
    /// False when a script can't run inside a transaction.
    pub transactional: bool,
}

/// SQL scripts for one ticket: mentioned/changed `.sql` files plus explicit adds, minus excludes.
pub fn scripts_for(db: &Db, t: &Task) -> Result<Vec<Script>> {
    let excluded: Vec<String> = db.sql_entries(t.id)?.into_iter().filter(|(_, x)| *x).map(|(p, _)| p).collect();
    let files = crate::refs::find(db, t, &db.comments(t.id)?, &db.links(t.id)?);
    let mut out: Vec<Script> = vec![];
    for f in files {
        let is_sql = f.abs.extension().map_or(false, |e| e.eq_ignore_ascii_case("sql"));
        let abs = f.abs.to_string_lossy().to_string();
        if !is_sql || excluded.iter().any(|x| *x == f.path || *x == abs) || out.iter().any(|s| s.path == f.abs) {
            continue;
        }
        out.push(Script { task: t.id, path: f.abs, label: f.path });
    }
    // Numbered migrations (001_, 002_ …) run in name order.
    out.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(out)
}

/// Statements Postgres won't run inside a transaction block.
fn non_transactional(upper: &str) -> Option<&'static str> {
    if upper.contains("CONCURRENTLY") {
        Some("CREATE/DROP INDEX CONCURRENTLY")
    } else if upper.contains("ALTER TYPE") && upper.contains("ADD VALUE") {
        Some("ALTER TYPE … ADD VALUE")
    } else if upper.contains("VACUUM") {
        Some("VACUUM")
    } else if upper.contains("CREATE DATABASE") || upper.contains("DROP DATABASE") {
        Some("CREATE/DROP DATABASE")
    } else {
        None
    }
}

fn has_own_transaction(upper: &str) -> bool {
    // Ignore function bodies ($$ … $$), where BEGIN/END are PL/pgSQL blocks.
    let mut in_body = false;
    for l in upper.lines().map(str::trim) {
        let toggles = l.matches("$$").count();
        if !in_body && (l.starts_with("BEGIN;") || l == "BEGIN" || l.starts_with("COMMIT") || l.starts_with("ROLLBACK") || l.starts_with("START TRANSACTION")) {
            return true;
        }
        if toggles % 2 == 1 {
            in_body = !in_body;
        }
    }
    false
}

pub fn plan(db: &Db, release: Release) -> Result<Plan> {
    let tasks = db.release_tasks(release.id)?;
    let mut scripts = vec![];
    let mut warnings = vec![];
    let mut transactional = true;
    for t in &tasks {
        if t.status != "done" {
            warnings.push(format!("CR-{} is {} (not done yet)", t.id, t.status));
        }
        for s in scripts_for(db, t)? {
            let text = std::fs::read_to_string(&s.path).unwrap_or_default();
            let upper = text.to_uppercase();
            if let Some(what) = non_transactional(&upper) {
                transactional = false;
                warnings.push(format!("{} uses {what}, which can't run in a transaction, so the master script isn't wrapped in one", s.label));
            }
            if has_own_transaction(&upper) {
                transactional = false;
                warnings.push(format!("{} has its own BEGIN/COMMIT, so the master script isn't wrapped in a transaction", s.label));
            }
            for (kw, what) in [("DROP TABLE", "drops a table"), ("DROP COLUMN", "drops a column"), ("TRUNCATE", "truncates a table"), ("DROP SCHEMA", "drops a schema")] {
                if upper.contains(kw) {
                    warnings.push(format!("{} {what}: back up first", s.label));
                }
            }
            scripts.push(s);
        }
    }
    Ok(Plan { release, tasks, scripts, warnings, transactional })
}

pub fn out_dir(release: &Release) -> PathBuf {
    Db::home().join("releases").join(&release.name)
}

/// Write release.sql and RELEASE.md. Returns (sql path, notes path).
pub fn build(db: &Db, p: &Plan, dir: &Path, psql: bool) -> Result<(PathBuf, PathBuf)> {
    if p.tasks.is_empty() {
        bail!("release {} has no tickets yet (approve some with y, or `cr release add <id>`)", p.release.name);
    }
    std::fs::create_dir_all(dir)?;
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    let sql_path = dir.join("release.sql");
    let notes_path = dir.join("RELEASE.md");

    // ---- master SQL ----
    let mut sql = format!(
        "-- ▲ Code Red release {} · master SQL\n-- generated {now} · {} script(s) from {} ticket(s)\n",
        p.release.name,
        p.scripts.len(),
        p.tasks.len()
    );
    if psql {
        sql += &format!("-- run: psql \"$DATABASE_URL\" -f {}\n\\set ON_ERROR_STOP on\n", sql_path.display());
    }
    for w in &p.warnings {
        sql += &format!("-- WARNING: {w}\n");
    }
    if p.transactional && !p.scripts.is_empty() {
        sql += "\nBEGIN;\n";
    }
    for s in &p.scripts {
        let t = p.tasks.iter().find(|t| t.id == s.task);
        let text = std::fs::read_to_string(&s.path)?;
        sql += &format!(
            "\n-- ============================================================\n-- CR-{} {} ({})\n-- file: {}\n-- ============================================================\n{}\n",
            s.task,
            t.map(|t| t.title.as_str()).unwrap_or(""),
            t.map(|t| t.project.as_str()).unwrap_or(""),
            s.label,
            text.trim_end()
        );
    }
    if p.transactional && !p.scripts.is_empty() {
        sql += "\nCOMMIT;\n";
    }
    if p.scripts.is_empty() {
        sql += "\n-- (no SQL in this release)\n";
    }
    std::fs::write(&sql_path, sql)?;

    // ---- runbook ----
    let mut md = format!("# Release {}\n\nGenerated {now} · {} ticket(s) · {} SQL script(s)\n\n", p.release.name, p.tasks.len(), p.scripts.len());
    if !p.warnings.is_empty() {
        md += "## ⚠ Warnings\n\n";
        for w in &p.warnings {
            md += &format!("- {w}\n");
        }
        md += "\n";
    }
    md += "## Deploy steps\n\n";
    let mut step = 1;
    if !p.scripts.is_empty() {
        md += &format!("{step}. Back up / snapshot the database.\n");
        step += 1;
        md += &format!(
            "{step}. Run the master SQL{}: `{}`\n",
            if p.transactional { " (one transaction: all or nothing)" } else { " (NOT in one transaction, see warnings)" },
            if psql { format!("psql \"$DATABASE_URL\" -f {}", sql_path.display()) } else { sql_path.display().to_string() }
        );
        step += 1;
    }
    let mut projects: Vec<String> = p.tasks.iter().map(|t| t.project.clone()).collect();
    projects.sort();
    projects.dedup();
    for proj in &projects {
        let waiting = db
            .project_path(proj)?
            .and_then(|r| crate::ship::unpushed(&r))
            .map(|(n, b)| format!(" (↑{n} on {b})"))
            .unwrap_or_default();
        md += &format!("{step}. Push {proj}{waiting}: `cr push -p {proj}`\n");
        step += 1;
    }
    let manual: Vec<&Task> = p.tasks.iter().filter(|t| !t.deploy_notes.trim().is_empty()).collect();
    if !manual.is_empty() {
        md += &format!("{step}. Do the per-ticket steps below.\n");
        step += 1;
    }
    md += &format!("{step}. Mark it shipped: `cr release ship`\n\n## Tickets\n");
    for t in &p.tasks {
        md += &format!("\n### CR-{} {}\n\n{} · {} · {}\n", t.id, t.title, t.project, t.epic.as_deref().unwrap_or("no epic"), t.status);
        let scripts: Vec<&Script> = p.scripts.iter().filter(|s| s.task == t.id).collect();
        if !scripts.is_empty() {
            md += "\nSQL:\n";
            for s in scripts {
                md += &format!("- `{}`\n", s.label);
            }
        }
        if !t.deploy_notes.trim().is_empty() {
            md += &format!("\nDeploy notes:\n\n{}\n", t.deploy_notes.trim());
        }
    }
    std::fs::write(&notes_path, md)?;
    Ok((sql_path, notes_path))
}

/// Mark shipped and stamp each ticket.
pub fn ship(db: &Db, p: &Plan, me: &str, note: &str) -> Result<()> {
    db.tx(|| {
        db.ship_release(p.release.id, note)?;
        for t in &p.tasks {
            db.add_comment(t.id, "release-bot", &format!("🚢 released in {}", p.release.name))?;
        }
        db.log(None, me, "release", &format!("shipped {} ({} tickets)", p.release.name, p.tasks.len()), None)?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_transaction_hazards() {
        assert!(non_transactional("CREATE INDEX CONCURRENTLY IDX ON T(A);").is_some());
        assert!(non_transactional("ALTER TYPE MOOD ADD VALUE 'X';").is_some());
        assert!(non_transactional("CREATE VIEW V AS SELECT 1;").is_none());
        assert!(has_own_transaction("BEGIN;\nCREATE TABLE X();\nCOMMIT;"));
        assert!(!has_own_transaction("CREATE TABLE BEGINNINGS();"));
        assert!(!has_own_transaction("CREATE FUNCTION F() RETURNS VOID AS $$\nBEGIN\n  PERFORM 1;\nEND;\n$$ LANGUAGE PLPGSQL;"));
    }
}
