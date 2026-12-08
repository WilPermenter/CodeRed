//! Bulk ticket input: a forgiving markdown-ish list, or a JSON array.
//!
//! ```text
//! ## auth                         <- heading sets the epic for following items
//! - Fix token refresh race [p1] #bug
//!     Body lines are indented under the item.
//! - Add logout endpoint @api ~inbox   <- @epic overrides, ~status sets status
//! ```

use crate::db::{norm_tag, normalize_status, parse_priority, slug};
use anyhow::{bail, Result};

#[derive(Debug, Default, Clone)]
pub struct Item {
    pub title: String,
    pub body: String,
    pub priority: Option<i64>,
    pub tags: Vec<String>,
    pub epic: Option<String>,
    pub status: Option<String>,
}

/// Parse inline tokens out of a single title line.
pub fn parse_line(line: &str) -> Result<Item> {
    let mut it = Item::default();
    let mut words = vec![];
    for w in line.split_whitespace() {
        let lw = w.to_lowercase();
        if lw.starts_with("[p") && lw.ends_with(']') && lw.len() == 4 {
            it.priority = Some(parse_priority(&lw[1..3])?);
        } else if lw.starts_with("!p") && lw.len() == 3 {
            it.priority = Some(parse_priority(&lw[1..])?);
        } else if w.len() > 1 && w.starts_with('#') && w[1..].starts_with(|c: char| c.is_alphabetic()) {
            it.tags.push(norm_tag(w));
        } else if w.len() > 1 && w.starts_with('@') {
            it.epic = Some(slug(&w[1..]));
        } else if w.len() > 1 && w.starts_with('~') && normalize_status(&w[1..]).is_ok() {
            it.status = Some(normalize_status(&w[1..])?.to_string());
        } else {
            words.push(w);
        }
    }
    it.title = words.join(" ");
    Ok(it)
}

pub fn parse_list(input: &str) -> Result<Vec<Item>> {
    let mut items: Vec<Item> = vec![];
    let mut epic: Option<String> = None;
    let mut in_body = false;
    for raw in input.lines() {
        if raw.trim().is_empty() {
            if in_body {
                if let Some(last) = items.last_mut() {
                    last.body.push('\n');
                }
            }
            continue;
        }
        let indented = raw.starts_with(' ') || raw.starts_with('\t');
        if indented && !items.is_empty() {
            let last = items.last_mut().unwrap();
            let line = strip_indent(raw);
            if !last.body.is_empty() && !last.body.ends_with('\n') {
                last.body.push('\n');
            }
            last.body.push_str(line);
            in_body = true;
            continue;
        }
        in_body = false;
        let line = raw.trim();
        if let Some(h) = line.strip_prefix('#') {
            if h.starts_with('#') || h.starts_with(' ') {
                let name = h.trim_start_matches('#').trim();
                epic = if name.is_empty() || name.eq_ignore_ascii_case("none") { None } else { Some(slug(name)) };
                continue;
            }
        }
        let line = strip_bullet(line);
        let mut it = parse_line(line)?;
        if it.title.is_empty() {
            continue;
        }
        if it.epic.is_none() {
            it.epic = epic.clone();
        }
        items.push(it);
    }
    for it in &mut items {
        it.body = it.body.trim_end().to_string();
    }
    Ok(items)
}

fn strip_indent(s: &str) -> &str {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        if c == '\t' {
            return &s[i + 1..];
        }
        if c != ' ' || n == 4 {
            return &s[i..];
        }
        n += 1;
    }
    ""
}

fn strip_bullet(s: &str) -> &str {
    let s = s.trim_start();
    for p in ["- [ ] ", "- [x] ", "* [ ] ", "- ", "* ", "+ ", "[ ] "] {
        if let Some(r) = s.strip_prefix(p) {
            return r.trim_start();
        }
    }
    // "1. " / "12) "
    let digits = s.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &s[digits..];
        if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return r.trim_start();
        }
    }
    s
}

pub fn parse_json(input: &str) -> Result<Vec<Item>> {
    let v: serde_json::Value = serde_json::from_str(input)?;
    let arr = match v {
        serde_json::Value::Array(a) => a,
        o @ serde_json::Value::Object(_) => vec![o],
        _ => bail!("expected a JSON array of tickets"),
    };
    let mut out = vec![];
    for o in arr {
        let s = |k: &str| o.get(k).and_then(|x| x.as_str()).map(String::from);
        let title = s("title").unwrap_or_default();
        if title.trim().is_empty() {
            bail!("ticket without a title: {o}");
        }
        let priority = match o.get("priority") {
            Some(serde_json::Value::Number(n)) => Some(parse_priority(&n.to_string())?),
            Some(serde_json::Value::String(p)) => Some(parse_priority(p)?),
            _ => None,
        };
        let tags = match o.get("tags") {
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str()).map(norm_tag).collect(),
            Some(serde_json::Value::String(t)) => t.split([',', ' ']).filter(|x| !x.is_empty()).map(norm_tag).collect(),
            _ => vec![],
        };
        let status = match s("status") {
            Some(st) => Some(normalize_status(&st)?.to_string()),
            None => None,
        };
        out.push(Item {
            title: title.trim().to_string(),
            body: s("body").or_else(|| s("description")).unwrap_or_default(),
            priority,
            tags,
            epic: s("epic").map(|e| slug(&e)),
            status,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_with_epics_tokens_and_bodies() {
        let input = "## Auth\n- Fix token refresh [p1] #bug\n    line one\n    line two\n- Logout @api ~inbox\n\n# none\n1. Plain thing\n";
        let items = parse_list(input).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].title, "Fix token refresh");
        assert_eq!(items[0].priority, Some(1));
        assert_eq!(items[0].tags, vec!["bug"]);
        assert_eq!(items[0].epic.as_deref(), Some("auth"));
        assert_eq!(items[0].body, "line one\nline two");
        assert_eq!(items[1].epic.as_deref(), Some("api"));
        assert_eq!(items[1].status.as_deref(), Some("inbox"));
        assert_eq!(items[2].epic, None);
        assert_eq!(items[2].title, "Plain thing");
    }

    #[test]
    fn issue_numbers_are_not_tags() {
        let it = parse_line("fix issue #123 now").unwrap();
        assert_eq!(it.title, "fix issue #123 now");
        assert!(it.tags.is_empty());
    }

    #[test]
    fn parses_json() {
        let items = parse_json(r#"[{"title":"A","priority":"p0","tags":["x"],"epic":"Big Thing"}]"#).unwrap();
        assert_eq!(items[0].priority, Some(0));
        assert_eq!(items[0].epic.as_deref(), Some("big-thing"));
    }
}
