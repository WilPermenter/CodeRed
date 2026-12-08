use super::{App, InputKind, Mode, COLS};
use crate::db::{actor_label, claim_alive, Task};
use crate::fmt::ago;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;
use std::time::Duration;

const RED: Color = Color::Rgb(230, 57, 70);
const DIM: Color = Color::Rgb(110, 110, 120);
const SEL_BG: Color = Color::Rgb(58, 28, 34);

pub fn status_color(s: &str) -> Color {
    match s {
        "inbox" => Color::Rgb(199, 146, 234),
        "todo" => Color::Rgb(97, 175, 239),
        "doing" => Color::Rgb(229, 192, 123),
        "blocked" => RED,
        "review" => Color::Rgb(86, 182, 194),
        "done" => Color::Rgb(152, 195, 121),
        _ => DIM,
    }
}

fn prio_span(p: i64) -> Span<'static> {
    match p {
        0 => Span::styled(" P0 ", Style::new().bg(RED).fg(Color::White).bold()),
        1 => Span::styled("P1", Style::new().fg(Color::Rgb(255, 140, 90)).bold()),
        2 => Span::styled("P2", Style::new().fg(DIM)),
        _ => Span::styled("P3", Style::new().fg(Color::Rgb(70, 70, 80))),
    }
}

fn epic_color(key: &str) -> Color {
    const PAL: [Color; 8] = [
        Color::Rgb(198, 120, 221),
        Color::Rgb(86, 182, 194),
        Color::Rgb(97, 175, 239),
        Color::Rgb(152, 195, 121),
        Color::Rgb(229, 192, 123),
        Color::Rgb(224, 108, 117),
        Color::Rgb(209, 154, 102),
        Color::Rgb(171, 178, 191),
    ];
    let h = key.bytes().fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    PAL[h as usize % PAL.len()]
}

fn wrap(s: &str, w: usize, max_lines: usize) -> Vec<String> {
    let w = w.max(4);
    let mut out: Vec<String> = vec![];
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let mut word: String = word.to_string();
        while word.chars().count() > w {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            let head: String = word.chars().take(w).collect();
            word = word.chars().skip(w).collect();
            out.push(head);
        }
        if cur.is_empty() {
            cur = word;
        } else if cur.chars().count() + 1 + word.chars().count() <= w {
            cur.push(' ');
            cur.push_str(&word);
        } else {
            out.push(std::mem::replace(&mut cur, word));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.len() > max_lines {
        out.truncate(max_lines);
        let last = out.last_mut().unwrap();
        let keep: String = last.chars().take(w.saturating_sub(1)).collect();
        *last = format!("{keep}…");
    }
    out
}

fn card<'a>(t: &Task, w: usize, me: &str, show_project: bool) -> ListItem<'a> {
    let mut lines: Vec<Line> = vec![];
    let mut head = vec![Span::styled(format!("CR-{}", t.id), Style::new().bold().fg(Color::White)), Span::raw(" "), prio_span(t.priority)];
    if let Some(st) = &t.agent_state {
        let (txt, style) = match st.as_str() {
            "needs_you" => (" ❓ needs you", Style::new().fg(Color::Rgb(229, 192, 123)).bold()),
            "chat_requested" => (" 💬 wants chat", Style::new().fg(Color::Rgb(199, 146, 234)).bold()),
            "running" => (" 🤖 working", Style::new().fg(Color::Rgb(86, 182, 194))),
            "queued" => (" ⏳ starting", Style::new().fg(DIM)),
            "chatting" => (" 🗨 in chat", Style::new().fg(Color::Rgb(152, 195, 121))),
            "paused" => (" ⏸ paused", Style::new().fg(RED).bold()),
            _ => (" 🤖 idle", Style::new().fg(DIM)),
        };
        head.push(Span::styled(txt, style));
    } else if let Some(c) = &t.claimed_by {
        let label = actor_label(c, me);
        let alive = claim_alive(c);
        let (icon, color) = if label == "you" { ("●", Color::Rgb(152, 195, 121)) } else if alive { ("🤖", Color::Rgb(86, 182, 194)) } else { ("💤", DIM) };
        let who = if label == "agent" { String::new() } else { format!("{label} ") };
        head.push(Span::styled(format!(" {icon} {who}{}", t.claimed_at.as_deref().map(ago).unwrap_or_default()), Style::new().fg(color)));
    }
    if t.tags.iter().any(|x| x == "manual") {
        head.push(Span::styled(" ✋", Style::new().fg(Color::Rgb(229, 192, 123))));
    }
    match t.test_state.as_deref() {
        Some("pass") => head.push(Span::styled(" 🧪✓", Style::new().fg(Color::Rgb(152, 195, 121)).bold())),
        Some("fail") => head.push(Span::styled(" 🧪✗", Style::new().fg(RED).bold())),
        Some("blocked") => head.push(Span::styled(" 🧪?", Style::new().fg(Color::Rgb(229, 192, 123)).bold())),
        Some("queued") | Some("running") => head.push(Span::styled(" 🧪…", Style::new().fg(Color::Rgb(86, 182, 194)))),
        _ if !t.test_plan.trim().is_empty() && t.status == "review" => head.push(Span::styled(" 📋", Style::new().fg(DIM))),
        _ => {}
    }
    if t.release.is_some() && t.status == "done" {
        head.push(Span::styled(" 📦", Style::new().fg(DIM)));
    }
    lines.push(Line::from(head));
    let title_style = if t.status == "done" { Style::new().fg(DIM) } else { Style::new() };
    for l in wrap(&t.title, w, 3) {
        lines.push(Line::styled(l, title_style));
    }
    let mut meta: Vec<Span> = vec![];
    if show_project {
        meta.push(Span::styled(format!("{} ", t.project), Style::new().fg(DIM).italic()));
    }
    if let Some(e) = &t.epic {
        meta.push(Span::styled(format!("◆ {e} "), Style::new().fg(epic_color(e))));
    }
    for tag in t.tags.iter().filter(|x| *x != "manual") {
        meta.push(Span::styled(format!("#{tag} "), Style::new().fg(DIM)));
    }
    if !meta.is_empty() {
        lines.push(Line::from(meta));
    }
    lines.push(Line::raw(""));
    ListItem::new(Text::from(lines))
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let activity_h = if app.show_activity { 8 } else { 0 };
    let [header, board, activity, footer] = Layout::vertical([Constraint::Length(2), Constraint::Min(6), Constraint::Length(activity_h), Constraint::Length(1)]).areas(area);
    draw_header(f, app, header);
    draw_board(f, app, board);
    if app.show_activity {
        draw_activity(f, app, activity);
    }
    draw_footer(f, app, footer);
    match app.mode {
        Mode::Detail => draw_detail(f, app, area),
        Mode::Help => draw_help(f, area),
        Mode::Input(kind) => draw_input(f, app, kind, area),
        Mode::Files => draw_files(f, app, area),
        Mode::ConfirmTest => draw_confirm_test(f, app, area),
        Mode::Release => draw_release(f, app, area),
        Mode::Board => {}
    }
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let open = app.tasks.iter().filter(|t| t.status != "done").count();
    let doing = app.tasks.iter().filter(|t| t.status == "doing").count();
    let mut agents: Vec<&str> = app
        .tasks
        .iter()
        .filter_map(|t| t.claimed_by.as_deref())
        .filter(|c| *c != app.me && claim_alive(c) && !c.starts_with("agent-"))
        .collect();
    agents.sort();
    agents.dedup();
    let attention = app.tasks.iter().filter(|t| matches!(t.agent_state.as_deref(), Some("needs_you") | Some("chat_requested"))).count();
    let left = Line::from(vec![
        Span::styled(" ▲ CODE RED ", Style::new().bg(RED).fg(Color::White).bold()),
        Span::raw("  "),
        Span::styled("project ", Style::new().fg(DIM)),
        Span::styled(app.project.clone().unwrap_or_else(|| "all".into()), Style::new().bold()),
        Span::styled(" (p)", Style::new().fg(DIM)),
        Span::styled("   epic ", Style::new().fg(DIM)),
        Span::styled(app.epic.clone().unwrap_or_else(|| "all".into()), Style::new().bold().fg(app.epic.as_deref().map(epic_color).unwrap_or(Color::White))),
        Span::styled(" (e)", Style::new().fg(DIM)),
        if app.filter.is_empty() { Span::raw("") } else { Span::styled(format!("   filter “{}”", app.filter), Style::new().fg(Color::Rgb(229, 192, 123))) },
    ]);
    let mut usage_spans: Vec<Span> = vec![];
    if let Some((meters, age)) = &app.usage {
        use crate::usage::{dur, Verdict};
        let now = chrono::Utc::now().timestamp();
        let (green, yellow) = (Color::Rgb(152, 195, 121), Color::Rgb(229, 192, 123));
        let mut session_hits: Option<i64> = None;
        let mut week = None;
        for m in meters.iter().filter(|m| m.relevant()) {
            let c = if m.pct >= 85 { RED } else if m.pct >= 60 { yellow } else { green };
            usage_spans.push(Span::styled(format!("{} ", m.short()), Style::new().fg(DIM)));
            usage_spans.push(Span::styled(format!("{}%", m.pct), Style::new().fg(c).bold()));
            match m.pace(now) {
                Some(p) => {
                    usage_spans.push(Span::styled(format!(" ⏳{}  ", dur(p.left_secs)), Style::new().fg(Color::Gray)));
                    if m.short() == "session" {
                        session_hits = p.hits_limit_in;
                    } else {
                        week = Some(p);
                    }
                }
                None => usage_spans.push(Span::raw("  ")),
            }
        }
        // One verdict: an imminent session limit beats the weekly pace.
        let chip = |text: String, bg: Color| Span::styled(text, Style::new().bg(bg).fg(Color::Black).bold());
        if let Some(secs) = session_hits {
            usage_spans.push(chip(format!(" 🔥 session limit in ~{} ", dur(secs)), RED));
        } else if let Some(p) = week {
            usage_spans.push(match (p.verdict, p.ratio) {
                (Verdict::SlowDown, Some(r)) => chip(format!(" 🔥 {r:.1}× pace · slow down "), RED),
                (Verdict::OnPace, _) => chip(" ✓ on pace ".into(), yellow),
                (Verdict::SpeedUp, Some(r)) => chip(format!(" 🚀 {r:.1}× pace · room to push "), green),
                _ => Span::styled("fresh week", Style::new().fg(DIM)),
            });
        }
        usage_spans.push(Span::raw(" "));
        if *age > 2 * crate::usage::REFRESH_SECS {
            usage_spans.push(Span::styled("(stale) ", Style::new().fg(DIM)));
        }
        usage_spans.push(Span::styled("· ", Style::new().fg(DIM)));
    }
    if let Some((_, n, branch, policy)) = &app.unpushed {
        if *n > 0 {
            usage_spans.push(Span::styled(format!("↑{n} {branch} "), Style::new().fg(Color::Rgb(229, 192, 123)).bold()));
            usage_spans.push(Span::styled(if policy == "on-approve" { "(auto) · " } else { "(P) · " }, Style::new().fg(DIM)));
        }
    }
    let mut right_spans = vec![if app.paused { Span::styled(" ⛔ AGENTS PAUSED (!) ", Style::new().bg(RED).fg(Color::White).bold()) } else { Span::raw("") }];
    right_spans.push(Span::raw(" "));
    right_spans.extend(usage_spans);
    let right = Line::from(right_spans.into_iter().chain(vec![
        if attention > 0 { Span::styled(format!(" ❓ {attention} need you "), Style::new().bg(Color::Rgb(229, 192, 123)).fg(Color::Black).bold()) } else { Span::raw("") },
        Span::styled(format!(" {open} open · {doing} doing · "), Style::new().fg(DIM)),
        Span::styled(
            format!("🤖 {} active", agents.len() + app.tasks.iter().filter(|t| t.agent_state.as_deref() == Some("running")).count()),
            Style::new().fg(Color::Rgb(86, 182, 194)),
        ),
        Span::styled(" · ", Style::new().fg(DIM)),
        if app.watcher { Span::styled("⚡on ", Style::new().fg(Color::Rgb(229, 192, 123))) } else { Span::styled("⚡off ", Style::new().fg(DIM)) },
    ]).collect::<Vec<_>>());
    let [l, r] = Layout::horizontal([Constraint::Min(10), Constraint::Length(right.width() as u16)]).areas(Rect { height: 1, ..area });
    f.render_widget(Paragraph::new(left), l);
    f.render_widget(Paragraph::new(right), r);
}

fn draw_board(f: &mut Frame, app: &mut App, area: Rect) {
    let areas = Layout::horizontal([Constraint::Ratio(1, 6); 6]).spacing(0).split(area);
    let show_project = app.project.is_none();
    for (c, status) in COLS.iter().enumerate() {
        let focused = c == app.col;
        let color = status_color(status);
        let count = app.cols[c].len();
        let title = Line::from(vec![
            Span::styled(" ● ", Style::new().fg(color)),
            Span::styled(status.to_uppercase(), Style::new().fg(if focused { color } else { Color::Gray }).bold()),
            Span::styled(format!(" {count} "), Style::new().fg(DIM)),
        ]);
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(if focused { BorderType::Thick } else { BorderType::Rounded })
            .border_style(Style::new().fg(if focused { color } else { Color::Rgb(60, 60, 68) }))
            .title(title);
        let inner_w = areas[c].width.saturating_sub(4) as usize;
        let items: Vec<ListItem> = app.cols[c].iter().map(|&i| card(&app.tasks[i], inner_w, &app.me, show_project)).collect();
        if items.is_empty() {
            let hint = if *status == "inbox" { "agents drop ideas here" } else { "" };
            f.render_widget(Paragraph::new(Line::styled(hint, Style::new().fg(Color::Rgb(70, 70, 80)).italic())).block(block).alignment(Alignment::Center), areas[c]);
            continue;
        }
        let hl = if focused { Style::new().bg(SEL_BG) } else { Style::new() };
        let list = List::new(items).block(block).highlight_style(hl).highlight_symbol(if focused { "▌" } else { " " }).repeat_highlight_symbol(true);
        f.render_stateful_widget(list, areas[c], &mut app.states[c]);
    }
}

fn draw_activity(f: &mut Frame, app: &App, area: Rect) {
    let rows = area.height.saturating_sub(2) as usize;
    let lines: Vec<Line> = app
        .events
        .iter()
        .take(rows)
        .map(|e| {
            let who = actor_label(&e.actor, &app.me);
            let (kc, detail) = match e.kind.as_str() {
                "status" => (e.new_status.as_deref().map(status_color).unwrap_or(DIM), e.detail.clone()),
                "create" => (Color::Rgb(199, 146, 234), "created".into()),
                "comment" => (Color::Gray, format!("💬 {}", e.detail)),
                "trigger" => (Color::Rgb(229, 192, 123), format!("⚡ {}", e.detail)),
                "claim" => (Color::Rgb(86, 182, 194), format!("claimed {}", e.detail)),
                _ => (DIM, format!("{} {}", e.kind, e.detail)),
            };
            Line::from(vec![
                Span::styled(format!("{:>4} ", ago(&e.created_at)), Style::new().fg(DIM)),
                Span::styled(format!("{:<12}", who), Style::new().fg(if who == "you" { Color::Rgb(152, 195, 121) } else { Color::Rgb(86, 182, 194) })),
                Span::styled(e.task_id.map(|i| format!("CR-{i:<5}")).unwrap_or_default(), Style::new().bold()),
                Span::styled(format!("{detail:<28} "), Style::new().fg(kc)),
                Span::styled(e.title.clone().unwrap_or_default(), Style::new().fg(DIM)),
            ])
        })
        .collect();
    let block = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(Color::Rgb(60, 60, 68))).title(Span::styled(" activity (v) ", Style::new().fg(DIM)));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    if let Some((msg, at, is_err)) = &app.flash {
        if at.elapsed() < Duration::from_secs(4) {
            let st = if *is_err { Style::new().fg(Color::White).bg(RED) } else { Style::new().fg(Color::Rgb(152, 195, 121)) };
            f.render_widget(Paragraph::new(Span::styled(format!(" {msg} "), st)), area);
            return;
        }
    }
    let keys: &[(&str, &str)] = match app.mode {
        Mode::Detail => &[("j/k", "scroll"), ("c", "comment"), ("o", "chat"), ("A", "agent"), ("s", "start"), ("d", "done"), ("H/L", "move"), ("esc", "close")],
        _ => &[("←→/hl", "column"), ("↑↓/jk", "card"), ("H/L", "move"), ("⏎", "open"), ("a", "add"), ("s", "start"), ("d", "done"), ("c", "comment"), ("A", "agent"), ("o", "chat"), ("f", "files"), ("D", "diff"), ("y", "approve"), ("R", "release"), ("/", "filter"), ("p/e", "project/epic"), ("?", "help"), ("q", "quit")],
    };
    let mut spans = vec![];
    for (k, d) in keys {
        spans.push(Span::styled(format!(" {k} "), Style::new().fg(Color::Black).bg(Color::Rgb(90, 90, 100))));
        spans.push(Span::styled(format!(" {d}  "), Style::new().fg(DIM)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn popup(area: Rect, w: u16, h: u16) -> Rect {
    let [v] = Layout::vertical([Constraint::Length(h.min(area.height))]).flex(Flex::Center).areas(area);
    let [r] = Layout::horizontal([Constraint::Length(w.min(area.width))]).flex(Flex::Center).areas(v);
    r
}

fn draw_detail(f: &mut Frame, app: &App, area: Rect) {
    let Some((id, comments, links)) = &app.detail else { return };
    let Some(t) = app.tasks.iter().find(|t| t.id == *id).cloned().or_else(|| app.db.get_task(*id).ok()) else { return };
    let r = popup(area, (area.width * 3 / 4).max(60), area.height.saturating_sub(4));
    let mut lines: Vec<Line> = vec![
        Line::from(vec![Span::styled(format!("CR-{} ", t.id), Style::new().fg(RED).bold()), Span::styled(t.title.clone(), Style::new().bold())]),
        Line::from(vec![
            Span::styled(format!("{} ", t.status.to_uppercase()), Style::new().fg(status_color(&t.status)).bold()),
            prio_span(t.priority),
            Span::styled(format!("  {}", t.project), Style::new().fg(DIM)),
            t.epic.as_ref().map(|e| Span::styled(format!("  ◆ {e}"), Style::new().fg(epic_color(e)))).unwrap_or_default(),
            Span::styled(t.tags.iter().map(|x| format!("  #{x}")).collect::<String>(), Style::new().fg(DIM)),
        ]),
        Line::styled(
            format!(
                "created {} ago by {} · updated {} ago{}",
                ago(&t.created_at),
                t.created_by.as_deref().map(|c| actor_label(c, &app.me)).unwrap_or_default(),
                ago(&t.updated_at),
                t.claimed_by.as_deref().map(|c| format!(" · claimed by {} ({})", actor_label(c, &app.me), c)).unwrap_or_default()
            ),
            Style::new().fg(DIM),
        ),
        Line::raw(""),
    ];
    if t.body.trim().is_empty() {
        lines.push(Line::styled("(no description)", Style::new().fg(DIM).italic()));
    } else {
        for l in t.body.lines() {
            lines.push(Line::raw(l.to_string()));
        }
    }
    if !links.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled("LINKS", Style::new().fg(DIM).bold()));
        for l in links {
            let r: String = l.reference.chars().take(10).collect();
            lines.push(Line::from(vec![Span::styled(format!("  {} ", l.kind), Style::new().fg(DIM)), Span::styled(r, Style::new().fg(Color::Rgb(229, 192, 123))), Span::raw(format!(" {}", l.note))]));
        }
    }
    if !t.test_plan.trim().is_empty() || t.status == "review" {
        lines.push(Line::raw(""));
        let state = match t.test_state.as_deref() {
            Some("pass") => Span::styled("  🧪 PASSED", Style::new().fg(Color::Rgb(152, 195, 121)).bold()),
            Some("fail") => Span::styled("  🧪 FAILED", Style::new().fg(RED).bold()),
            Some("blocked") => Span::styled("  🧪 BLOCKED", Style::new().fg(Color::Rgb(229, 192, 123)).bold()),
            Some("queued") | Some("running") => Span::styled("  🧪 testing…", Style::new().fg(Color::Rgb(86, 182, 194))),
            Some("stopped") => Span::styled("  🧪 stopped", Style::new().fg(DIM)),
            _ => Span::raw(""),
        };
        lines.push(Line::from(vec![Span::styled("TEST PLAN  (T edit · t run testing agent)", Style::new().fg(DIM).bold()), state]));
        if t.test_plan.trim().is_empty() {
            lines.push(Line::styled("  (none yet)", Style::new().fg(DIM).italic()));
        }
        for l in t.test_plan.lines() {
            lines.push(Line::styled(format!("  {l}"), Style::new().fg(Color::Rgb(86, 182, 194))));
        }
    }
    if !t.deploy_notes.trim().is_empty() || t.release.is_some() || t.status == "review" {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("DEPLOY NOTES  (N edit · R release)", Style::new().fg(DIM).bold()),
            t.release.as_ref().map(|r| Span::styled(format!("  📦 {r}"), Style::new().fg(Color::Rgb(229, 192, 123)).bold())).unwrap_or_default(),
        ]));
        if t.deploy_notes.trim().is_empty() {
            lines.push(Line::styled("  (none: nothing special for prod)", Style::new().fg(DIM).italic()));
        }
        for l in t.deploy_notes.lines() {
            lines.push(Line::styled(format!("  {l}"), Style::new().fg(Color::Rgb(229, 192, 123))));
        }
    }
    if !app.files.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled("FILES  (1-9 opens in your editor, f for the list)", Style::new().fg(DIM).bold()));
        for (i, r) in app.files.iter().enumerate().take(12) {
            lines.push(Line::from(vec![
                Span::styled(if i < 9 { format!("  [{}] ", i + 1) } else { "      ".into() }, Style::new().fg(Color::Rgb(229, 192, 123)).bold()),
                Span::styled(r.label(), Style::new().fg(Color::Rgb(97, 175, 239))),
                Span::styled(format!("  {}", r.source), Style::new().fg(DIM)),
            ]));
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(format!("COMMENTS ({})", comments.len()), Style::new().fg(DIM).bold()));
    for c in comments {
        lines.push(Line::from(vec![
            Span::styled(format!("  {} ", actor_label(&c.author, &app.me)), Style::new().fg(Color::Rgb(86, 182, 194)).bold()),
            Span::styled(format!("{} ago", ago(&c.created_at)), Style::new().fg(DIM)),
        ]));
        for l in c.body.lines() {
            lines.push(Line::raw(format!("    {l}")));
        }
    }
    let block = Block::bordered()
        .border_type(BorderType::Thick)
        .border_style(Style::new().fg(status_color(&t.status)))
        .title(Span::styled(" ticket ", Style::new().bold()))
        .title_bottom(Line::styled(" y approve · D diff · t test · T plan · c comment · 1-9 open file · o chat · A agent · K stop · s start · d done · H/L move · +/- priority · esc close ", Style::new().fg(DIM)));
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }).scroll((app.detail_scroll, 0)), r);
}

fn draw_input(f: &mut Frame, app: &mut App, kind: InputKind, area: Rect) {
    let multi = App::multiline(kind);
    let title = match kind {
        InputKind::Add => format!(" new ticket → {} in {}   ([p1] #tag @epic) ", COLS[app.col].to_uppercase(), app.target_project().unwrap_or_else(|| "?".into())),
        InputKind::Comment => {
            let t = app.selected();
            let to = t.and_then(|t| t.agent.clone()).filter(|_| t.map_or(false, |t| t.agent_state.is_some()));
            format!(" comment on CR-{}{} ", t.map(|t| t.id).unwrap_or(0), to.map(|a| format!(" → {a}")).unwrap_or_default())
        }
        InputKind::Block => format!(" why is CR-{} blocked? ", app.selected().map(|t| t.id).unwrap_or(0)),
        InputKind::Filter => " filter (esc clears) ".into(),
        InputKind::DeployNotes => format!(" deploy notes for CR-{} (SQL files · env/config · manual steps · order · rollback) ", app.selected().map(|t| t.id).unwrap_or(0)),
        InputKind::TestPlan => format!(" test plan for CR-{} (unit tests · Playwright steps → expected · manual checks) ", app.selected().map(|t| t.id).unwrap_or(0)),
    };
    let hint = if multi { " Ctrl+S send · Enter new line · Ctrl+E edit in $EDITOR · Esc keep draft " } else { " Enter ok · Esc cancel " };
    let w = (area.width * 7 / 10).max(50).min(area.width);
    let h = if multi { (area.height * 6 / 10).clamp(8, 24) } else { 3 };
    let r = popup(area, w, h);
    let inner_w = r.width.saturating_sub(2) as usize;
    let inner_h = r.height.saturating_sub(2) as usize;
    app.tb.width = inner_w.saturating_sub(1).max(1);
    let (lines, row, col) = app.tb.layout();
    if row < app.tb.scroll {
        app.tb.scroll = row;
    } else if row >= app.tb.scroll + inner_h {
        app.tb.scroll = row + 1 - inner_h;
    }
    let visible: Vec<Line> = lines.iter().skip(app.tb.scroll).take(inner_h).map(|l| Line::raw(l.clone())).collect();
    let mut block = Block::bordered()
        .border_type(BorderType::Thick)
        .border_style(Style::new().fg(RED))
        .title(Span::styled(title, Style::new().bold()))
        .title_bottom(Line::styled(hint, Style::new().fg(DIM)));
    if multi && lines.len() > inner_h {
        block = block.title(Line::styled(format!(" {}/{} ", row + 1, lines.len()), Style::new().fg(DIM)).right_aligned());
    }
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(visible).block(block), r);
    f.set_cursor_position((r.x + 1 + col as u16, r.y + 1 + (row - app.tb.scroll) as u16));
}

fn draw_release(f: &mut Frame, app: &App, area: Rect) {
    let Some(p) = &app.release_plan else { return };
    let yellow = Color::Rgb(229, 192, 123);
    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled(format!("{} ticket(s) · {} SQL script(s) · ", p.tasks.len(), p.scripts.len()), Style::new().fg(Color::Gray)),
            if p.scripts.is_empty() { Span::raw("") } else if p.transactional { Span::styled("one transaction", Style::new().fg(Color::Rgb(152, 195, 121))) } else { Span::styled("NOT one transaction", Style::new().fg(RED).bold()) },
        ]),
        Line::raw(""),
    ];
    if p.tasks.is_empty() {
        lines.push(Line::styled("Empty. Approved tickets (y) land here.", Style::new().fg(DIM).italic()));
    }
    for t in &p.tasks {
        let scripts: Vec<&crate::release::Script> = p.scripts.iter().filter(|s| s.task == t.id).collect();
        lines.push(Line::from(vec![
            Span::styled(format!("CR-{:<5}", t.id), Style::new().bold()),
            Span::styled(format!("{:<14}", t.project), Style::new().fg(DIM)),
            Span::raw(t.title.clone()),
            if t.status != "done" { Span::styled(format!("  ({})", t.status), Style::new().fg(yellow)) } else { Span::raw("") },
            if t.deploy_notes.trim().is_empty() { Span::raw("") } else { Span::styled("  📝 notes", Style::new().fg(Color::Rgb(86, 182, 194))) },
        ]));
        for s in scripts {
            lines.push(Line::styled(format!("        🗄  {}", s.label), Style::new().fg(Color::Rgb(97, 175, 239))));
        }
    }
    if !p.warnings.is_empty() {
        lines.push(Line::raw(""));
        for w in &p.warnings {
            lines.push(Line::styled(format!("⚠ {w}"), Style::new().fg(yellow)));
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(format!("files go to {}", crate::release::out_dir(&p.release).display()), Style::new().fg(DIM)));
    let h = (lines.len() as u16 + 2).clamp(10, area.height.saturating_sub(4));
    let r = popup(area, (area.width * 8 / 10).max(70), h);
    let block = Block::bordered()
        .border_type(BorderType::Thick)
        .border_style(Style::new().fg(RED))
        .title(Span::styled(format!(" 📦 release {} ", p.release.name), Style::new().bold()))
        .title_bottom(Line::styled(" b build · o open master SQL · n open runbook · S S mark shipped · esc ", Style::new().fg(DIM)));
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), r);
}

fn draw_confirm_test(f: &mut Frame, app: &App, area: Rect) {
    let Some(t) = app.selected() else { return };
    let mut lines: Vec<Line> = vec![
        Line::from(vec![Span::styled(format!("CR-{} ", t.id), Style::new().fg(RED).bold()), Span::styled(t.title.clone(), Style::new().bold())]),
        Line::styled("A fresh testing agent will carry out this plan: run unit tests, drive Playwright for UI steps,", Style::new().fg(DIM)),
        Line::styled("add missing tests if the plan asks. It won't change app code or push.", Style::new().fg(DIM)),
        Line::raw(""),
    ];
    for l in t.test_plan.lines() {
        lines.push(Line::raw(l.to_string()));
    }
    let h = (lines.len() as u16 + 3).clamp(10, area.height.saturating_sub(4));
    let r = popup(area, (area.width * 7 / 10).max(60), h);
    let block = Block::bordered()
        .border_type(BorderType::Thick)
        .border_style(Style::new().fg(Color::Rgb(86, 182, 194)))
        .title(Span::styled(" 🧪 start testing agent? ", Style::new().bold()))
        .title_bottom(Line::styled(" Enter start · T edit plan · Esc cancel ", Style::new().fg(DIM)));
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), r);
}

fn draw_files(f: &mut Frame, app: &mut App, area: Rect) {
    let items: Vec<ListItem> = app
        .files
        .iter()
        .enumerate()
        .map(|(i, r)| {
            ListItem::new(Line::from(vec![
                Span::styled(if i < 9 { format!(" {} ", i + 1) } else { "   ".into() }, Style::new().fg(Color::Rgb(229, 192, 123)).bold()),
                Span::styled(r.label(), Style::new().bold()),
                Span::styled(format!("  {}", r.source), Style::new().fg(DIM)),
            ]))
        })
        .collect();
    let h = (items.len() as u16 + 2).min(area.height.saturating_sub(4)).max(4);
    let r = popup(area, (area.width * 6 / 10).max(50), h);
    let block = Block::bordered()
        .border_type(BorderType::Thick)
        .border_style(Style::new().fg(RED))
        .title(Span::styled(format!(" open in {} ", crate::refs::editor()), Style::new().bold()))
        .title_bottom(Line::styled(" Enter/1-9 open · esc back ", Style::new().fg(DIM)));
    f.render_widget(Clear, r);
    f.render_stateful_widget(List::new(items).block(block).highlight_style(Style::new().bg(SEL_BG)).highlight_symbol("▌"), r, &mut app.files_state);
}

fn draw_help(f: &mut Frame, area: Rect) {
    let rows = [
        ("Navigate", ""),
        ("h j k l / arrows", "move between columns and cards"),
        ("1-6", "jump to a column"),
        ("g / G", "top / bottom of column"),
        ("Enter / space", "open ticket"),
        ("Tickets", ""),
        ("a / n", "new ticket in this column (inline [p1] #tag @epic)"),
        ("H / L  or  < / >", "move ticket left / right a column"),
        ("s", "start: claim it yourself and move to doing"),
        ("d / X", "done / dropped"),
        ("b", "blocked (asks why)"),
        ("c", "comment"),
        ("+ / -", "raise / lower priority"),
        ("m", "toggle #manual (agents and triggers leave it alone)"),
        ("u", "release claim"),
        ("Agents", ""),
        ("A / W", "hand to a detached agent (W = in its own git worktree)"),
        ("c", "comment = message the agent (it resumes with only new comments)"),
        ("o / O", "open the agent's session live, like /resume (O interrupts it)"),
        ("K", "stop this agent now (paused; A resumes)"),
        ("Review", ""),
        ("T", "edit the ticket's test plan"),
        ("N", "edit the ticket's deploy notes (SQL, config, manual steps)"),
        ("R", "release: tickets, master SQL script, runbook, mark shipped"),
        ("t", "review the plan, then start a testing agent (unit + Playwright)"),
        ("D", "diff: the ticket's commits, or its worktree branch"),
        ("y", "approve: done + merge worktree branch + wrap up agent"),
        ("P P", "push this project now (one push for everything approved)"),
        ("! !", "KILL SWITCH: stop all agents + triggers (again to lift)"),
        ("Files & usage", ""),
        ("f", "files mentioned in the ticket → open in $EDITOR (hx)"),
        ("1-9", "in the ticket view: open that file at its line"),
        ("header", "plan usage like /usage, refreshed every 10 min (no tokens)"),
        ("View", ""),
        ("p", "cycle project (all → each)"),
        ("e", "cycle epic"),
        ("/", "filter text   (esc clears filters)"),
        ("v", "toggle activity feed"),
        ("q", "quit"),
    ];
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, d)| {
            if d.is_empty() {
                Line::styled(format!(" {k}"), Style::new().fg(RED).bold())
            } else {
                Line::from(vec![Span::styled(format!("   {k:<20}"), Style::new().bold()), Span::styled(d.to_string(), Style::new().fg(Color::Gray))])
            }
        })
        .collect();
    let r = popup(area, 74, lines.len() as u16 + 2);
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(Block::bordered().border_type(BorderType::Thick).border_style(Style::new().fg(RED)).title(" ▲ CODE RED · keys ")), r);
}
