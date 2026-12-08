//! Claude plan usage (the `/usage` numbers). `claude -p /usage` is answered locally without a
//! model call, so polling it costs no tokens. Cached in the database so every board shares it.
//!
//! On top of the raw percentages we compute pace: how far through the window we are versus how
//! much of the limit is used, so the board can say "slow down" or "room to speed up".

use crate::db::Db;
use anyhow::{bail, Result};
use chrono::{Datelike, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use std::process::Command;

pub const REFRESH_SECS: i64 = 600;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Meter {
    pub label: String,
    pub pct: u32,
    /// As printed, e.g. "Dec 9, 7am".
    pub resets: Option<String>,
    /// Parsed reset time (unix seconds).
    #[serde(default)]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verdict {
    JustReset,
    SpeedUp,
    OnPace,
    SlowDown,
}

#[derive(Debug, Clone)]
pub struct Pace {
    pub left_secs: i64,
    /// Share of the window already gone, 0..1.
    pub elapsed: f64,
    /// Usage share ÷ time share. 1.0 = exactly on pace to hit 100% at reset.
    pub ratio: Option<f64>,
    /// At the current rate, seconds until 100% — only if that's before the reset.
    pub hits_limit_in: Option<i64>,
    pub verdict: Verdict,
    /// Weekly only: % per day you can still spend, and % per day you've averaged.
    pub per_day_left: Option<f64>,
    pub per_day_avg: Option<f64>,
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

    /// The two limits that matter: the session window and the all-models week.
    pub fn relevant(&self) -> bool {
        matches!(self.short().as_str(), "session" | "week")
    }

    pub fn window_secs(&self) -> Option<i64> {
        match self.short().as_str() {
            "session" => Some(5 * 3600),
            s if s.ends_with("week") || s.ends_with("wk") => Some(7 * 86400),
            _ => None,
        }
    }

    pub fn pace(&self, now: i64) -> Option<Pace> {
        let reset = self.resets_at?;
        let window = self.window_secs()?;
        let left = (reset - now).max(0);
        let elapsed_secs = (window - left).clamp(0, window);
        let elapsed = elapsed_secs as f64 / window as f64;
        let used = self.pct as f64 / 100.0;
        // Too early in the window for a rate to mean anything.
        let early = elapsed < 0.03 || elapsed_secs < 600;
        let ratio = (!early).then(|| used / elapsed);
        let hits_limit_in = ratio.and_then(|_| {
            let rate = used / elapsed_secs as f64; // fraction per second
            let to_full = ((1.0 - used) / rate) as i64;
            (rate > 0.0 && to_full < left).then_some(to_full)
        });
        let verdict = match ratio {
            None => Verdict::JustReset,
            Some(_) if used >= 1.0 => Verdict::SlowDown,
            Some(r) if r > 1.05 => Verdict::SlowDown,
            Some(r) if r >= 0.85 => Verdict::OnPace,
            Some(_) => Verdict::SpeedUp,
        };
        let weekly = window >= 86400;
        let days_left = left as f64 / 86400.0;
        let days_gone = elapsed_secs as f64 / 86400.0;
        Some(Pace {
            left_secs: left,
            elapsed,
            ratio,
            hits_limit_in,
            verdict,
            per_day_left: (weekly && days_left > 0.04).then(|| (100.0 - self.pct as f64).max(0.0) / days_left),
            per_day_avg: (weekly && days_gone > 0.04).then(|| self.pct as f64 / days_gone),
        })
    }
}

/// "1d 6h", "3h 05m", "42m"
pub fn dur(secs: i64) -> String {
    let s = secs.max(0);
    let (d, h, m) = (s / 86400, (s % 86400) / 3600, (s % 3600) / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

/// Parse "Dec 9, 7am" / "Dec 8, 1:20am" in `tz` (IANA name) to unix seconds.
pub fn parse_reset(text: &str, tz: &str, now: i64) -> Option<i64> {
    let zone: chrono_tz::Tz = tz.parse().ok()?;
    let mut cleaned = text.trim().to_uppercase();
    // "7AM" → "7:00AM": chrono needs the minutes.
    if let Some((date, time)) = cleaned.rsplit_once(", ") {
        if !time.contains(':') {
            if let Some(i) = time.find(|c: char| c.is_ascii_alphabetic()) {
                cleaned = format!("{date}, {}:00{}", &time[..i], &time[i..]);
            }
        }
    }
    let year = zone.timestamp_opt(now, 0).single()?.year();
    let try_year = |y: i32| -> Option<i64> {
        let s = format!("{cleaned} {y}");
        let naive = ["%b %d, %I:%M%p %Y"].iter().find_map(|f| NaiveDateTime::parse_from_str(&s, f).ok())?;
        zone.from_local_datetime(&naive).earliest().map(|d| d.timestamp())
    };
    let t = try_year(year)?;
    // "Jan 2" seen in late December belongs to next year.
    if t < now - 2 * 86400 { try_year(year + 1) } else { Some(t) }
}

pub fn parse(text: &str, now: i64) -> Vec<Meter> {
    let mut out = vec![];
    for line in text.lines() {
        let Some((label, rest)) = line.split_once(": ") else { continue };
        let rest = rest.trim();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() || !rest[digits.len()..].starts_with("% used") {
            continue;
        }
        let (resets, tz) = match rest.split_once("resets ") {
            Some((_, r)) => {
                let (when, tz) = match r.split_once(" (") {
                    Some((w, z)) => (w.trim(), Some(z.trim_end_matches(')').trim().to_string())),
                    None => (r.trim(), None),
                };
                (Some(when.to_string()), tz)
            }
            None => (None, None),
        };
        let local_tz = || std::env::var("TZ").ok().or_else(|| std::fs::read_to_string("/etc/timezone").ok().map(|s| s.trim().to_string()));
        let resets_at = resets.as_deref().and_then(|w| parse_reset(w, &tz.clone().or_else(local_tz).unwrap_or_else(|| "UTC".into()), now));
        out.push(Meter { label: label.trim().to_string(), pct: digits.parse().unwrap_or(0), resets, resets_at });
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
    let meters = parse(text, chrono::Utc::now().timestamp());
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

/// Refresh in a background thread if the cache is older than REFRESH_SECS, or a window has
/// reset since it was taken. A short claim keeps several boards from all fetching at once.
pub fn refresh_in_background(db: &Db) {
    let now = chrono::Utc::now().timestamp();
    let fresh = cached(db).map_or(false, |(m, age)| age < REFRESH_SECS && !m.iter().any(|m| m.resets_at.map_or(false, |r| r <= now)) && m.iter().all(|m| m.resets.is_none() || m.resets_at.is_some()));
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

    // 2026-12-08 00:40 CST
    const NOW: i64 = 1796712000;

    #[test]
    fn parses_usage_text_with_reset_times() {
        let t = "You are currently using your subscription\n\nCurrent session: 11% used · resets Dec 8, 1:20am (America/Chicago)\nCurrent week (all models): 63% used · resets Dec 9, 7am (America/Chicago)\nCurrent week (Fable): 1% used · resets Dec 9, 7am (America/Chicago)\n\nLast 24h · 419 requests\n  64%  Check which models";
        let m = parse(t, NOW);
        assert_eq!(m.len(), 3);
        assert_eq!((m[0].short().as_str(), m[0].pct, m[0].resets.as_deref()), ("session", 11, Some("Dec 8, 1:20am")));
        // Dec 8 1:20am CST = 07:20 UTC
        assert_eq!(m[0].resets_at, Some(1796714400));
        assert_eq!(m[1].resets_at, Some(1796821200)); // Dec 9 7am CST = 13:00 UTC
        assert!(m[0].relevant() && m[1].relevant() && !m[2].relevant());
    }

    #[test]
    fn year_rollover() {
        // Seen Dec 30: "Jan 2, 7am" is next year.
        let dec30 = 1798617600; // 2026-12-30 ~ UTC
        let t = parse_reset("Jan 2, 7am", "America/Chicago", dec30).unwrap();
        assert!(t > dec30 && t - dec30 < 5 * 86400);
    }

    #[test]
    fn pace_verdicts() {
        let week = |pct, left_days: f64| Meter { label: "Current week (all models)".into(), pct, resets: None, resets_at: Some(NOW + (left_days * 86400.0) as i64) };
        // 63% used with 1.25 days left of 7: 82% of the week gone → under pace.
        let p = week(63, 1.25).pace(NOW).unwrap();
        assert_eq!(p.verdict, Verdict::SpeedUp);
        assert!((p.per_day_left.unwrap() - 29.6).abs() < 0.5);
        // 80% used, only half the week gone → too fast, hits the limit before reset.
        let p = week(80, 3.5).pace(NOW).unwrap();
        assert_eq!(p.verdict, Verdict::SlowDown);
        assert!(p.hits_limit_in.unwrap() < 3 * 86400);
        // Just reset.
        assert_eq!(week(1, 6.99).pace(NOW).unwrap().verdict, Verdict::JustReset);
        assert_eq!(dur(30 * 3600 + 120), "1d 6h");
        assert_eq!(dur(3 * 3600 + 5 * 60), "3h 05m");
    }
}
