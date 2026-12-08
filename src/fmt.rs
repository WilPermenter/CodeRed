//! Text output. Compact by default (cheap for agents to read), colored only on a terminal.

use crate::db::{actor_label, Comment, Event, Link, Task};

pub fn ago(ts: &str) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(ts) else { return ts.to_string() };
    let secs = (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s if s < 86400 * 60 => format!("{}d", s / 86400),
        s if s < 86400 * 730 => format!("{}mo", s / (86400 * 30)),
        s => format!("{}y", s / (86400 * 365)),
    }
}

/// "7d" / "24h" / "2w" / "30m" -> SQLite date modifier.
pub fn since_modifier(s: &str) -> Option<String> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = num.parse().ok()?;
    Some(match unit {
        "m" | "min" => format!("-{n} minutes"),
        "h" => format!("-{n} hours"),
        "d" => format!("-{n} days"),
        "w" => format!("-{} days", n * 7),
        "mo" => format!("-{n} months"),
        "y" => format!("-{n} years"),
        _ => return None,
    })
}

pub struct Style {
    pub on: bool,
    pub me: String,
}

impl Style {
    pub fn paint(&self, code: &str, s: &str) -> String {
        if self.on && !s.is_empty() {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    pub fn status(&self, s: &str, width: usize) -> String {
        let code = match s {
            "inbox" => "35",
            "todo" => "34",
            "doing" => "33;1",
            "blocked" => "31;1",
            "review" => "36",
            "done" => "32",
            _ => "2",
        };
        self.paint(code, &format!("{s:<width$}"))
    }

    pub fn prio(&self, p: i64) -> String {
        let code = match p {
            0 => "41;97;1",
            1 => "31;1",
            2 => "0",
            _ => "2",
        };
        self.paint(code, &format!("p{p}"))
    }

    pub fn task_line(&self, t: &Task, show_project: bool) -> String {
        let mut s = format!(
            "{} {} {} ",
            self.paint("1", &format!("{:<7}", format!("CR-{}", t.id))),
            self.prio(t.priority),
            self.status(&t.status, 7)
        );
        if show_project {
            s += &self.paint("2", &format!("{:<14} ", t.project));
        }
        if let Some(e) = &t.epic {
            s += &self.paint("35", &format!("[{e}] "));
        }
        s += &t.title;
        for tag in &t.tags {
            s += &self.paint("2", &format!(" #{tag}"));
        }
        if let Some(c) = &t.claimed_by {
            s += &self.paint("36", &format!(" @{}", c));
            if let Some(at) = &t.claimed_at {
                s += &self.paint("2", &format!(" {}", ago(at)));
            }
        }
        s
    }

    pub fn task_full(&self, t: &Task, comments: &[Comment], links: &[Link], history: &[Event]) -> String {
        let mut o = format!("{}  {}\n", self.paint("1;31", &format!("CR-{}", t.id)), self.paint("1", &t.title));
        o += &format!(
            "project: {}  epic: {}  status: {}  priority: {}",
            t.project,
            t.epic.as_deref().unwrap_or("-"),
            self.status(&t.status, 0),
            self.prio(t.priority)
        );
        if !t.tags.is_empty() {
            o += &format!("  tags: {}", t.tags.join(","));
        }
        o += "\n";
        if let Some(c) = &t.claimed_by {
            o += &format!("claimed: {c} ({} ago)  ", t.claimed_at.as_deref().map(ago).unwrap_or_default());
        }
        o += &self.paint(
            "2",
            &format!(
                "created: {} by {}  updated: {} ago{}",
                &t.created_at[..10.min(t.created_at.len())],
                t.created_by.as_deref().unwrap_or("?"),
                ago(&t.updated_at),
                t.closed_at.as_deref().map(|c| format!("  closed: {}", &c[..10.min(c.len())])).unwrap_or_default()
            ),
        );
        o += "\n";
        if !t.body.trim().is_empty() {
            o += &format!("\n{}\n", t.body.trim_end());
        }
        if !links.is_empty() {
            o += &format!("\n{}\n", self.paint("1", "links:"));
            for l in links {
                let r = if l.kind == "commit" { l.reference.chars().take(10).collect() } else { l.reference.clone() };
                o += &format!("  {} {} {}\n", l.kind, self.paint("33", &r), l.note);
            }
        }
        if !comments.is_empty() {
            o += &format!("\n{}\n", self.paint("1", &format!("comments ({}):", comments.len())));
            for c in comments {
                o += &format!(
                    "  {} {}\n",
                    self.paint("36", &format!("[{} {}]", &c.created_at[..16.min(c.created_at.len())], c.author)),
                    indent_rest(&c.body, "    ")
                );
            }
        }
        if !history.is_empty() {
            o += &format!("\n{}\n", self.paint("1", "history:"));
            for e in history.iter().rev() {
                o += &format!("  {} {} {} {}\n", self.paint("2", &e.created_at[..16.min(e.created_at.len())]), e.actor, e.kind, e.detail);
            }
        }
        o
    }

    pub fn event_line(&self, e: &Event) -> String {
        format!(
            "{:>4} {} {} {} {}{}",
            ago(&e.created_at),
            self.paint("36", &format!("{:<10}", actor_label(&e.actor, &self.me))),
            e.task_id.map(|i| self.paint("1", &format!("CR-{i}"))).unwrap_or_default(),
            self.paint("33", &e.kind),
            e.detail,
            e.title.as_deref().filter(|_| e.kind != "create").map(|t| self.paint("2", &format!("  · {t}"))).unwrap_or_default()
        )
    }
}

fn indent_rest(s: &str, pad: &str) -> String {
    let mut lines = s.trim_end().lines();
    let mut out = lines.next().unwrap_or("").to_string();
    for l in lines {
        out.push('\n');
        out.push_str(pad);
        out.push_str(l);
    }
    out
}
