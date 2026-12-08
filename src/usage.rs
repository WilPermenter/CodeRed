//! Claude plan usage (the `/usage` numbers). `claude -p /usage` is answered locally without a
//! model call, so polling it costs no tokens. Cached in the database so every board shares it.

use crate::db::Db;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::process::Command;

pub const REFRESH_SECS: i64 = 600;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Meter {
    pub label: String,
    pub pct: u32,
    pub resets: Option<String>,
}

impl Meter {
    /// "Current session" → "session", "Current week (all models)" → "week", "Current week (Fable)" → "Fable wk"
    pub fn short(&self) -> String {
        let l = self.label.trim();
        if l.eq_ignore_ascii_case("current session") {
            return "session".into();
        }
        if let Some(rest) = l.strip_prefix("Current week") {
            let inner = rest.trim().trim_start_matches('(').trim_end_matches(')').trim();
            return if inner.is_empty() || inner.eq_ignore_ascii_case("all models") { "week".into() } else { format!("{inner} wk") };
        }
        l.to_string()
    }
}

pub fn parse(text: &str) -> Vec<Meter> {
    let mut out = vec![];
    for line in text.lines() {
        let Some((label, rest)) = line.split_once(": ") else { continue };
        let rest = rest.trim();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() || !rest[digits.len()..].starts_with("% used") {
            continue;
        }
        let resets = rest.split_once("resets ").map(|(_, r)| r.split(" (").next().unwrap_or(r).trim().to_string());
        out.push(Meter { label: label.trim().to_string(), pct: digits.parse().unwrap_or(0), resets });
    }
    out
}

pub fn fetch() -> Result<Vec<Meter>> {
    let dir = Db::home();
    std::fs::create_dir_all(&dir)?;
    let out = Command::new(crate::agent::claude_bin())
        .args(["-p", "/usage", "--output-format", "json", "--no-session-persistence"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .output()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let text = v.get("result").and_then(|r| r.as_str()).unwrap_or("");
    let meters = parse(text);
    if meters.is_empty() {
        bail!("couldn't read usage from claude: {}", text.lines().next().unwrap_or("no output"));
    }
    Ok(meters)
}

pub fn store(db: &Db, meters: &[Meter]) -> Result<()> {
    db.meta_set("usage", &serde_json::to_string(meters)?)?;
    db.meta_set("usage_at", &chrono::Utc::now().timestamp().to_string())
}

/// Cached meters and their age in seconds.
pub fn cached(db: &Db) -> Option<(Vec<Meter>, i64)> {
    let meters: Vec<Meter> = serde_json::from_str(&db.meta_get("usage").ok()??).ok()?;
    let at: i64 = db.meta_get("usage_at").ok()??.parse().ok()?;
    Some((meters, chrono::Utc::now().timestamp() - at))
}

/// Refresh in a background thread if the cache is older than REFRESH_SECS.
/// A short claim in the database keeps several boards from all fetching at once.
pub fn refresh_in_background(db: &Db) {
    let now = chrono::Utc::now().timestamp();
    let fresh = cached(db).map_or(false, |(_, age)| age < REFRESH_SECS);
    let busy = db.meta_get("usage_fetching").ok().flatten().and_then(|t| t.parse::<i64>().ok()).map_or(false, |t| now - t < 120);
    if fresh || busy || db.meta_set("usage_fetching", &now.to_string()).is_err() {
        return;
    }
    std::thread::spawn(|| {
        if let Ok(db) = Db::open() {
            if let Ok(m) = fetch() {
                let _ = store(&db, &m);
            }
            let _ = db.meta_set("usage_fetching", "0");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_usage_text() {
        let t = "You are currently using your subscription\n\nCurrent session: 11% used · resets Dec 8, 1:20am (America/Chicago)\nCurrent week (all models): 63% used · resets Dec 9, 7am (America/Chicago)\nCurrent week (Fable): 1% used · resets Dec 9, 7am (America/Chicago)\n\nLast 24h · 419 requests\n  64%  Check which models";
        let m = parse(t);
        assert_eq!(m.len(), 3);
        assert_eq!((m[0].short().as_str(), m[0].pct, m[0].resets.as_deref()), ("session", 11, Some("Dec 8, 1:20am")));
        assert_eq!((m[1].short().as_str(), m[1].pct), ("week", 63));
        assert_eq!(m[2].short(), "Fable wk");
    }
}
