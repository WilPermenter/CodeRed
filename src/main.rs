mod agent;
mod bulk;
mod db;
mod fmt;
mod git;
mod refs;
mod release;
mod ship;
mod usage;
mod tester;
mod tui;
mod watch;

use anyhow::{anyhow, bail, Result};
use clap::{Parser, Subcommand};
use db::{normalize_status, parse_id, parse_priority, Db, Edit, Filter, NewTask, OPEN_STATUSES};
use fmt::Style;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "cr", version, about = "Code Red: a local ticket system for one human and many agents.\nRun `cr` with no arguments for the board.")]
struct Cli {
    /// Act as this identity (default: auto-detected Claude session, else $USER)
    #[arg(long = "as", global = true, env = "CR_AGENT")]
    actor: Option<String>,
    /// Machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,
    /// Project name (default: detected from the git repo you're in)
    #[arg(short = 'p', long, global = true)]
    project: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a ticket, or many: with no title, reads a list (or JSON array) from stdin
    Add {
        title: Vec<String>,
        #[arg(short, long)]
        body: Option<String>,
        #[arg(short, long)]
        epic: Option<String>,
        #[arg(short = 'P', long)]
        priority: Option<String>,
        #[arg(short, long, value_delimiter = ',')]
        tags: Vec<String>,
        /// Initial status (default todo)
        #[arg(short, long)]
        status: Option<String>,
    },
    /// List tickets (default: open tickets in this project)
    Ls {
        /// Every project
        #[arg(short = 'A', long)]
        all_projects: bool,
        #[arg(short, long, value_delimiter = ',')]
        status: Vec<String>,
        #[arg(short, long)]
        epic: Option<String>,
        #[arg(short, long)]
        tag: Option<String>,
        /// Only tickets claimed by me
        #[arg(long)]
        mine: bool,
        /// Include done/dropped
        #[arg(short, long)]
        all: bool,
        #[arg(short = 'n', long)]
        limit: Option<i64>,
    },
    /// Show full ticket(s): body, comments, links
    Show {
        #[arg(required = true)]
        ids: Vec<String>,
        /// Include the change history
        #[arg(long)]
        history: bool,
    },
    /// Move tickets to a status: cr mv 12 13 review
    Mv {
        #[arg(required = true, num_args = 2..)]
        args: Vec<String>,
        /// Also leave this comment
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Claim a ticket and move it to doing
    Start {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// Claim the top-priority unclaimed todo in this project and start it
    Next {
        #[arg(short, long)]
        epic: Option<String>,
    },
    /// Mark done
    Done {
        #[arg(required = true)]
        ids: Vec<String>,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Hand off for review (fires review triggers)
    Review {
        id: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Mark blocked with a reason
    Block {
        id: String,
        #[arg(short, long)]
        message: String,
    },
    /// Drop (won't do)
    Drop {
        #[arg(required = true)]
        ids: Vec<String>,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Edit fields
    Edit {
        id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(short, long)]
        body: Option<String>,
        /// Append a paragraph to the body
        #[arg(long)]
        append: Option<String>,
        #[arg(short = 'P', long)]
        priority: Option<String>,
        /// Epic key, or "none" to clear
        #[arg(short, long)]
        epic: Option<String>,
        #[arg(short, long, value_delimiter = ',')]
        tag: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        untag: Vec<String>,
    },
    /// Comment on a ticket (text, or "-" / nothing to read stdin)
    Comment {
        id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Claim without changing status
    Claim {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// Give up your claim on a ticket
    Unclaim {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// Full-text search across all projects: titles, bodies, comments, commit hashes
    Search {
        #[arg(required = true)]
        query: Vec<String>,
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: i64,
        /// Pass the query to SQLite FTS5 as-is
        #[arg(long)]
        raw: bool,
        /// Only this project (-p) instead of everything
        #[arg(long)]
        here: bool,
    },
    /// Attach a reference (commit hash by default) to a ticket
    Link {
        id: String,
        reference: String,
        #[arg(long, default_value = "commit")]
        kind: String,
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Epics: ls | add | show | edit | close
    Epic {
        #[command(subcommand)]
        cmd: Option<EpicCmd>,
    },
    /// Projects: ls | rename
    Project {
        #[command(subcommand)]
        cmd: Option<ProjectCmd>,
    },
    /// Recent activity (all projects unless -p)
    Log {
        #[arg(long, default_value = "24h")]
        since: String,
        #[arg(short = 'n', long, default_value_t = 40)]
        limit: i64,
    },
    /// Agent briefing: how to use cr + what's going on in this project
    Prime,
    /// Print (or install) the CLAUDE.md snippet that teaches agents about Code Red
    ClaudeMd {
        /// Append it to this file if not already there (e.g. ~/.claude/CLAUDE.md)
        #[arg(long)]
        install: Option<PathBuf>,
    },
    /// Agent triggers: run something when a ticket enters a status
    Trigger {
        #[command(subcommand)]
        cmd: Option<TriggerCmd>,
    },
    /// Recent trigger runs and their logs
    Runs {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: i64,
    },
    /// Run the engine for triggers and detached agents (started automatically when needed)
    Watch {
        /// Max agents/trigger commands running at once
        #[arg(long, default_value_t = 4)]
        max: usize,
        #[arg(long)]
        quiet: bool,
    },
    /// Hand a ticket to a detached Claude agent with its own session. Steer it with comments.
    Assign {
        id: String,
        /// Work in a separate git worktree on branch cr-<id> (safe for many agents in one repo)
        #[arg(short, long)]
        worktree: bool,
        /// Extra instructions for the agent
        #[arg(short, long)]
        message: Option<String>,
        /// Take the ticket even if someone else holds it
        #[arg(long)]
        force: bool,
    },
    /// Stop an agent now (it's paused until resumed). --all is the kill switch for everything.
    Stop {
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Resume a stopped agent, or lift the kill switch with --all
    Resume {
        id: Option<String>,
        #[arg(long)]
        all: bool,
        /// What to tell it (default: "Continue where you left off.")
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Take the ticket back from its detached agent
    Unassign { id: String },
    /// Open a ticket's agent session interactively (like /resume). It goes back to detached when you exit.
    Chat {
        id: String,
        /// Interrupt the agent if it's mid-run
        #[arg(long)]
        stop: bool,
    },
    /// (agents) Ask the human a short question on the ticket, then end your run
    Ask {
        id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// (agents) Ask the human to open an interactive chat, then end your run
    ChatRequest {
        id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Show or set a ticket's test plan (text, or "-" for stdin)
    Testplan {
        id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Show or set a ticket's deploy notes for prod (text, or "-" for stdin)
    Deploynotes {
        id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// SQL scripts a ticket ships: list, or `add <path>` / `rm <path>`
    Sql {
        id: String,
        action: Option<String>,
        path: Option<String>,
    },
    /// Releases: what ships next, master SQL script + deploy runbook
    Release {
        #[command(subcommand)]
        cmd: Option<ReleaseCmd>,
    },
    /// Start a testing agent on a ticket's test plan (after you've reviewed it)
    Test {
        id: String,
        /// Extra instructions for the tester
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Show a ticket's changes (worktree branch, or commits mentioning it) in your pager
    Diff { id: String },
    /// Approve: mark done, merge the agent's worktree branch if any, wrap up the agent
    Approve {
        id: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Push this project's branch now (everything approved goes in one push)
    Push {
        /// Set when pushing happens for this project: manual (default) or on-approve
        #[arg(long)]
        policy: Option<String>,
    },
    /// Files mentioned in a ticket (body, comments, linked commits)
    Files { id: String },
    /// Open a file mentioned in a ticket in your editor ($CR_EDITOR / $EDITOR / hx)
    Open {
        id: String,
        /// Which one (from `cr files`); default 1
        n: Option<usize>,
    },
    /// Claude plan usage, same numbers as /usage (cached 10 min; free, no tokens)
    Usage {
        #[arg(long)]
        refresh: bool,
        /// Include per-model meters (e.g. Fable)
        #[arg(long)]
        all: bool,
    },
    /// Detached agents and what they're doing
    Agents {
        /// Set the flags passed to every agent's `claude` command
        #[arg(long)]
        flags: Option<String>,
    },
    /// Write every ticket out as markdown (for a git-tracked snapshot)
    Export { dir: PathBuf },
    /// Install the git post-commit hook in this repo (links "CR-12" commits, "fixes CR-12" closes)
    Hook,
    #[command(hide = true)]
    GitHook { event: String },
    /// The kanban board (same as running `cr` alone)
    Tui,
}

#[derive(Subcommand)]
enum EpicCmd {
    Ls {
        #[arg(short = 'A', long)]
        all_projects: bool,
    },
    Add {
        key: String,
        title: Vec<String>,
        #[arg(short, long)]
        description: Option<String>,
    },
    Show { key: String },
    Edit {
        key: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(short, long)]
        description: Option<String>,
    },
    Close { key: String },
    Reopen { key: String },
}

#[derive(Subcommand)]
enum ReleaseCmd {
    /// What's in the open release (or a named one)
    Show { name: Option<String> },
    /// All releases
    Ls,
    /// Put tickets in the open release
    Add {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Take tickets out of their release
    Rm {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Write the master SQL script and RELEASE.md runbook
    Build {
        name: Option<String>,
        #[arg(long)]
        out: Option<PathBuf>,
        /// Plain SQL (no psql \set ON_ERROR_STOP)
        #[arg(long)]
        plain: bool,
    },
    /// Mark the open release as deployed
    Ship {
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Rename the open release (e.g. to a version)
    Rename { name: String },
}

#[derive(Subcommand)]
enum ProjectCmd {
    Ls,
    Rename { old: String, new: String },
}

#[derive(Subcommand)]
enum TriggerCmd {
    Ls,
    /// Add a trigger. --preset review sets up an automatic code-review agent
    Add {
        name: String,
        /// Status that fires it (e.g. review)
        #[arg(long)]
        on: Option<String>,
        /// Shell command; gets $CR_TASK_ID $CR_PROJECT $CR_PROMPT $CR_AGENT in env
        #[arg(long)]
        command: Option<String>,
        /// Prompt template ({id} {project} {status} {epic}), exposed as $CR_PROMPT
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        preset: Option<String>,
        /// Limit to one project (default: all)
        #[arg(long)]
        only_project: Option<String>,
    },
    Rm { id: i64 },
    On { id: i64 },
    Off { id: i64 },
    /// Fire a trigger on a ticket right now (ignores status)
    Fire { id: i64, task: String },
}

struct Ctx {
    db: Db,
    actor: String,
    json: bool,
    project_flag: Option<String>,
    st: Style,
}

impl Ctx {
    fn project(&self) -> Result<Option<String>> {
        if let Some(p) = &self.project_flag {
            return Ok(Some(p.clone()));
        }
        git::detect_project(&self.db)
    }
    fn require_project(&self) -> Result<String> {
        self.project()?
            .ok_or_else(|| anyhow!("not inside a git repo, so pass -p <project> (see `cr project ls`)"))
    }
    fn print<T: serde::Serialize>(&self, v: &T, text: impl FnOnce() -> String) {
        if self.json {
            println!("{}", serde_json::to_string(v).unwrap());
        } else {
            let s = text();
            if !s.is_empty() {
                println!("{}", s.trim_end());
            }
        }
    }
}

/// Default identity: the Claude Code session we're running under, else the login user.
fn resolve_actor(flag: Option<String>) -> String {
    if let Some(a) = flag.filter(|s| !s.trim().is_empty()) {
        return a.trim().to_string();
    }
    #[cfg(target_os = "linux")]
    {
        let mut pid = std::os::unix::process::parent_id();
        for _ in 0..16 {
            if pid <= 1 {
                break;
            }
            if std::fs::read_to_string(format!("/proc/{pid}/comm")).map_or(false, |c| c.trim() == "claude") {
                return format!("claude-{pid}");
            }
            let Some(next) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse().ok()))
            else {
                break;
            };
            pid = next;
        }
    }
    std::env::var("USER").unwrap_or_else(|_| "me".into())
}

fn read_stdin() -> Result<String> {
    if std::io::stdin().is_terminal() {
        bail!("expected input on stdin (pipe a list or use a heredoc)");
    }
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    Ok(s)
}

fn main() {
    // Behave like a normal Unix tool when piped into `head` etc.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if let Err(e) = real_main() {
        eprintln!("cr: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    let actor = resolve_actor(cli.actor);
    let db = Db::open()?;
    let ctx = Ctx {
        db,
        st: Style { on: std::io::stdout().is_terminal() && !cli.json, me: actor.clone() },
        actor,
        json: cli.json,
        project_flag: cli.project,
    };
    match cli.cmd {
        None | Some(Cmd::Tui) => {
            if !std::io::stdout().is_terminal() && std::env::var("CR_TUI_SNAPSHOT").is_err() {
                bail!("the board needs a terminal; agents should run `cr prime`");
            }
            let project = ctx.project()?;
            tui::run(ctx.db, ctx.actor, project)
        }
        Some(cmd) => run(&ctx, cmd),
    }
}

fn run(ctx: &Ctx, cmd: Cmd) -> Result<()> {
    let db = &ctx.db;
    let me = ctx.actor.as_str();
    match cmd {
        Cmd::Tui => unreachable!(),
        Cmd::Add { title, body, epic, priority, tags, status } => {
            let project = ctx.require_project()?;
            let pid = db.ensure_project(&project, None)?;
            let items = if title.is_empty() {
                let input = read_stdin()?;
                if input.trim_start().starts_with('[') || input.trim_start().starts_with('{') {
                    bulk::parse_json(&input)?
                } else {
                    bulk::parse_list(&input)?
                }
            } else {
                let mut it = bulk::parse_line(&title.join(" "))?;
                if let Some(b) = body.clone() {
                    it.body = b;
                }
                vec![it]
            };
            if items.is_empty() {
                bail!("nothing to add");
            }
            let default_status = status.as_deref().map(normalize_status).transpose()?.unwrap_or("todo");
            let flag_prio = priority.as_deref().map(parse_priority).transpose()?;
            let known_epics: Vec<String> = db.epics(Some(&project))?.into_iter().map(|e| e.key).collect();
            let created = db.tx(|| {
                let mut out = vec![];
                for it in &items {
                    let mut t = NewTask {
                        title: it.title.clone(),
                        body: it.body.clone(),
                        status: it.status.clone().unwrap_or_else(|| default_status.to_string()),
                        priority: it.priority.or(flag_prio).unwrap_or(2),
                        tags: it.tags.clone(),
                        epic: it.epic.clone().or_else(|| epic.as_deref().map(db::slug)),
                    };
                    for tg in &tags {
                        let tg = db::norm_tag(tg);
                        if !tg.is_empty() && !t.tags.contains(&tg) {
                            t.tags.push(tg);
                        }
                    }
                    let id = db.create_task(pid, &t, me)?;
                    out.push(db.get_task(id)?);
                }
                Ok(out)
            })?;
            let mut new_epics: Vec<String> = created.iter().filter_map(|t| t.epic.clone()).filter(|e| !known_epics.contains(e)).collect();
            new_epics.dedup();
            ctx.print(&created, || {
                let mut s: String = created.iter().map(|t| format!("+ {}\n", ctx.st.task_line(t, false))).collect();
                if !new_epics.is_empty() {
                    s += &format!("(new epic: {})\n", new_epics.join(", "));
                }
                s
            });
        }
        Cmd::Ls { all_projects, status, epic, tag, mine, all, limit } => {
            let project = if all_projects { None } else { ctx.project()? };
            let statuses: Vec<String> = if !status.is_empty() {
                status.iter().map(|s| normalize_status(s).map(String::from)).collect::<Result<_>>()?
            } else if all {
                vec![]
            } else {
                OPEN_STATUSES.iter().map(|s| s.to_string()).collect()
            };
            let f = Filter {
                project: project.clone(),
                statuses,
                epic,
                tag,
                claimed_by: mine.then(|| me.to_string()),
                limit,
                ..Default::default()
            };
            let tasks = db.list_tasks(&f)?;
            ctx.print(&tasks, || {
                if tasks.is_empty() {
                    return format!("no tickets{}", project.map(|p| format!(" in {p}")).unwrap_or_default());
                }
                tasks.iter().map(|t| ctx.st.task_line(t, project.is_none()) + "\n").collect()
            });
        }
        Cmd::Show { ids, history } => {
            let mut all = vec![];
            for id in &ids {
                let id = parse_id(id)?;
                let t = db.get_task(id)?;
                let c = db.comments(id)?;
                let l = db.links(id)?;
                let h = if history { db.events(Some(id), None, None, None, 200)? } else { vec![] };
                all.push((t, c, l, h));
            }
            if ctx.json {
                let v: Vec<_> = all
                    .iter()
                    .map(|(t, c, l, h)| serde_json::json!({"task": t, "comments": c, "links": l, "history": h}))
                    .collect();
                println!("{}", serde_json::to_string(&v)?);
            } else {
                let parts: Vec<String> = all.iter().map(|(t, c, l, h)| ctx.st.task_full(t, c, l, h)).collect();
                println!("{}", parts.join("\n────────\n").trim_end());
            }
        }
        Cmd::Mv { mut args, message } => {
            let status = normalize_status(&args.pop().unwrap())?;
            move_many(ctx, &args, status, message.as_deref())?;
        }
        Cmd::Done { ids, message } => move_many(ctx, &ids, "done", message.as_deref())?,
        Cmd::Drop { ids, message } => move_many(ctx, &ids, "dropped", message.as_deref())?,
        Cmd::Review { id, message } => {
            let t = db.get_task(parse_id(&id)?)?;
            let is_agent = me.starts_with("agent-") || me.starts_with("claude-");
            if is_agent && t.test_plan.trim().is_empty() {
                bail!("write a test plan first: `cr testplan {} -` with the steps on stdin (unit tests, Playwright UI scenarios, manual checks). Then run `cr review {}` again", t.id, t.id);
            }
            move_many(ctx, &[id], "review", message.as_deref())?
        }
        Cmd::Testplan { id, text } => {
            let id = parse_id(&id)?;
            if text.is_empty() {
                let t = db.get_task(id)?;
                ctx.print(&serde_json::json!({"task": id, "test_plan": t.test_plan, "test_state": t.test_state}), || {
                    if t.test_plan.trim().is_empty() { format!("CR-{id} has no test plan") } else { t.test_plan.clone() }
                });
            } else {
                let plan = if text.len() == 1 && text[0] == "-" { read_stdin()? } else { text.join(" ") };
                db.set_test_plan(id, plan.trim(), me)?;
                println!("test plan saved on CR-{id}");
            }
        }
        Cmd::Deploynotes { id, text } => {
            let id = parse_id(&id)?;
            if text.is_empty() {
                let t = db.get_task(id)?;
                ctx.print(&serde_json::json!({"task": id, "deploy_notes": t.deploy_notes, "release": t.release}), || {
                    if t.deploy_notes.trim().is_empty() { format!("CR-{id} has no deploy notes") } else { t.deploy_notes.clone() }
                });
            } else {
                let notes = if text.len() == 1 && text[0] == "-" { read_stdin()? } else { text.join(" ") };
                db.set_deploy_notes(id, notes.trim(), me)?;
                println!("deploy notes saved on CR-{id}");
            }
        }
        Cmd::Sql { id, action, path } => {
            let t = db.get_task(parse_id(&id)?)?;
            match (action.as_deref(), path) {
                (None, _) => {
                    let scripts = release::scripts_for(db, &t)?;
                    if scripts.is_empty() {
                        println!("no SQL scripts on CR-{0} (mention a .sql path, commit one with CR-{0} in the message, or `cr sql {0} add <path>`)", t.id);
                    }
                    for s in scripts {
                        println!("{}", s.label);
                    }
                }
                (Some(act @ ("add" | "rm")), Some(p)) => {
                    let base = refs::base_dir(db, &t);
                    let abs = if p.starts_with('/') { PathBuf::from(&p) } else { std::env::current_dir()?.join(&p) };
                    let stored = base.as_ref().and_then(|b| abs.strip_prefix(b).ok()).map(|r| r.to_string_lossy().to_string()).unwrap_or_else(|| abs.to_string_lossy().to_string());
                    if act == "add" && !abs.is_file() {
                        bail!("{} isn't a file", abs.display());
                    }
                    db.set_sql(t.id, &stored, act == "rm")?;
                    println!("{} {stored} {} CR-{}", if act == "rm" { "excluded" } else { "added" }, if act == "rm" { "from" } else { "to" }, t.id);
                }
                _ => bail!("usage: cr sql <id> [add|rm <path>]"),
            }
        }
        Cmd::Release { cmd } => release_cmd(ctx, cmd.unwrap_or(ReleaseCmd::Show { name: None }))?,
        Cmd::Test { id, message } => {
            let id = parse_id(&id)?;
            tester::queue(db, id, message.as_deref(), me)?;
            println!("🧪 tester-{id} queued; its report lands on CR-{id} as a comment");
        }
        Cmd::Block { id, message } => move_many(ctx, &[id], "blocked", Some(&format!("Blocked: {message}")))?,
        Cmd::Start { id, force } => {
            let t = db.start(parse_id(&id)?, me, force)?;
            ctx.print(&t, || format!("▶ {}", ctx.st.task_line(&t, false)));
        }
        Cmd::Next { epic } => {
            let project = ctx.require_project()?;
            match db.next(&project, epic.as_deref(), me)? {
                Some(t) => {
                    let c = db.comments(t.id)?;
                    let l = db.links(t.id)?;
                    ctx.print(&t, || ctx.st.task_full(&t, &c, &l, &[]));
                }
                None => ctx.print(&serde_json::Value::Null, || format!("nothing to pick up in {project} (no unclaimed todo tickets)")),
            }
        }
        Cmd::Edit { id, title, body, append, priority, epic, tag, untag } => {
            let e = Edit {
                title,
                body,
                append,
                priority: priority.as_deref().map(parse_priority).transpose()?,
                epic: epic.map(|e| if e.eq_ignore_ascii_case("none") || e.is_empty() { None } else { Some(e) }),
                add_tags: tag,
                rm_tags: untag,
            };
            let t = db.edit(parse_id(&id)?, &e, me)?;
            ctx.print(&t, || format!("~ {}", ctx.st.task_line(&t, false)));
        }
        Cmd::Comment { id, text } => {
            let body = if text.is_empty() || (text.len() == 1 && text[0] == "-") { read_stdin()? } else { text.join(" ") };
            if body.trim().is_empty() {
                bail!("empty comment");
            }
            let id = parse_id(&id)?;
            let cid = db.add_comment(id, me, body.trim())?;
            let t = db.get_task(id)?;
            let to_agent = t.agent_state.is_some() && t.agent.as_deref() != Some(me) && !matches!(t.agent_state.as_deref(), Some("chatting") | Some("paused"));
            if to_agent {
                agent::ensure_watcher(db)?;
            }
            ctx.print(&serde_json::json!({"comment_id": cid, "task_id": id}), || {
                if t.agent_state.as_deref() == Some("paused") {
                    format!("commented on CR-{id}; its agent is paused, `cr resume {id}` to wake it")
                } else if to_agent { format!("commented on CR-{id}; {} will pick it up in a few seconds", t.agent.clone().unwrap_or_default()) } else { format!("commented on CR-{id}") }
            });
        }
        Cmd::Claim { id, force } => {
            let t = db.claim(parse_id(&id)?, me, force)?;
            ctx.print(&t, || format!("claimed {}", ctx.st.task_line(&t, false)));
        }
        Cmd::Unclaim { id, force } => {
            let id = parse_id(&id)?;
            db.release(id, me, force)?;
            ctx.print(&serde_json::json!({"released": id}), || format!("released CR-{id}"));
        }
        Cmd::Search { query, limit, raw, here } => {
            let project = if here { ctx.project()? } else { None };
            let hits = db.search(&query.join(" "), raw, project.as_deref(), limit)?;
            if ctx.json {
                let v: Vec<_> = hits.iter().map(|(t, s)| serde_json::json!({"task": t, "match": s})).collect();
                println!("{}", serde_json::to_string(&v)?);
            } else if hits.is_empty() {
                println!("no matches");
            } else {
                for (t, snip) in &hits {
                    println!("{}", ctx.st.task_line(t, true));
                    println!("        {}", ctx.st.paint("2", snip));
                }
            }
        }
        Cmd::Link { id, reference, kind, note } => {
            let id = parse_id(&id)?;
            let added = db.add_link(id, &kind, &reference, &note, me)?;
            ctx.print(&serde_json::json!({"added": added}), || {
                if added { format!("linked {kind} {reference} to CR-{id}") } else { "already linked".into() }
            });
        }
        Cmd::Epic { cmd } => epic_cmd(ctx, cmd.unwrap_or(EpicCmd::Ls { all_projects: false }))?,
        Cmd::Project { cmd } => match cmd.unwrap_or(ProjectCmd::Ls) {
            ProjectCmd::Ls => {
                let ps = db.projects()?;
                ctx.print(&ps, || {
                    ps.iter()
                        .map(|p| format!("{:<20} {:>3} open {:>4} total  {}\n", p.name, p.open, p.total, ctx.st.paint("2", p.path.as_deref().unwrap_or(""))))
                        .collect()
                });
            }
            ProjectCmd::Rename { old, new } => {
                db.rename_project(&old, &new)?;
                println!("renamed {old} → {new}");
            }
        },
        Cmd::Log { since, limit } => {
            let modifier = fmt::since_modifier(&since).ok_or_else(|| anyhow!("bad --since '{since}' (try 30m, 24h, 7d, 2w)"))?;
            let project = ctx.project_flag.clone();
            let evs = db.events(None, project.as_deref(), Some(&modifier), None, limit)?;
            ctx.print(&evs, || {
                if evs.is_empty() {
                    return format!("no activity in the last {since}");
                }
                evs.iter().rev().map(|e| ctx.st.event_line(e) + "\n").collect()
            });
        }
        Cmd::Prime => prime(ctx)?,
        Cmd::ClaudeMd { install } => match install {
            None => print!("{}", CLAUDE_MD),
            Some(path) => {
                let existing = std::fs::read_to_string(&path).unwrap_or_default();
                if existing.contains(CLAUDE_MD_MARK) {
                    println!("{} already mentions Code Red; left it alone", path.display());
                } else {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    let sep = if existing.is_empty() || existing.ends_with("\n\n") { "" } else if existing.ends_with('\n') { "\n" } else { "\n\n" };
                    std::fs::write(&path, format!("{existing}{sep}{CLAUDE_MD}"))?;
                    println!("added the Code Red section to {}", path.display());
                }
            }
        },
        Cmd::Trigger { cmd } => trigger_cmd(ctx, cmd.unwrap_or(TriggerCmd::Ls))?,
        Cmd::Runs { limit } => {
            let runs = db.runs(limit)?;
            ctx.print(&runs, || {
                if runs.is_empty() {
                    return "no trigger runs yet".into();
                }
                runs.iter()
                    .map(|r| {
                        let state = match (&r.finished_at, r.exit_code) {
                            (None, _) => ctx.st.paint("33", "running"),
                            (Some(_), Some(0)) => ctx.st.paint("32", "ok"),
                            (Some(_), Some(c)) => ctx.st.paint("31", &format!("exit {c}")),
                            (Some(_), None) => ctx.st.paint("2", "gone"),
                        };
                        format!("#{:<4} {:<10} CR-{:<5} {:<8} {:>4} ago  {}\n", r.id, r.trigger, r.task_id, state, fmt::ago(&r.started_at), r.log_path.as_deref().unwrap_or(""))
                    })
                    .collect()
            });
        }
        Cmd::Watch { max, quiet } => watch::run(db, max.max(1), quiet)?,
        Cmd::Assign { id, worktree, message, force } => {
            let a = agent::assign(db, parse_id(&id)?, worktree, message.as_deref().unwrap_or(""), force, me)?;
            ctx.print(&a, || {
                format!(
                    "🤖 {} is on CR-{} (session {}…, in {}){}\n   steer it: cr comment {} \"...\"    talk live: cr chat {}",
                    a.agent, a.task, &a.session[..8], a.cwd,
                    if a.started_watcher { "\n   started the watcher in the background" } else { "" },
                    a.task, a.task
                )
            });
        }
        Cmd::Unassign { id } => {
            let id = parse_id(&id)?;
            let t = db.get_task(id)?;
            if t.agent_state.as_deref() == Some("running") {
                if let Some(pid) = db.running_agent_pid(id)? {
                    #[cfg(unix)]
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGTERM);
                    }
                }
            }
            db.unassign_agent(id, me)?;
            println!("CR-{id} is yours again (the session is kept: `cr chat {id}` still opens it)");
        }
        Cmd::Stop { id, all } => match (id, all) {
            (_, true) => {
                let n = agent::stop_all(db, me)?;
                println!("⛔ kill switch on: stopped {n} running process(es). Nothing starts until `cr resume --all`.");
            }
            (Some(id), false) => {
                let id = parse_id(&id)?;
                let killed = agent::stop(db, id, me)?;
                println!("⏸ agent-{id} {}. `cr resume {id}` to continue.", if killed { "stopped mid-run and paused" } else { "paused" });
            }
            (None, false) => bail!("give a ticket id, or --all for the kill switch"),
        },
        Cmd::Resume { id, all, message } => match (id, all) {
            (_, true) => {
                let n = agent::resume_all(db, me)?;
                println!("▶ kill switch off; resumed {n} paused agent(s)");
            }
            (Some(id), false) => {
                let id = parse_id(&id)?;
                agent::resume(db, id, me, message.as_deref())?;
                println!("▶ agent-{id} resuming");
            }
            (None, false) => bail!("give a ticket id, or --all to lift the kill switch"),
        },
        Cmd::Diff { id } => {
            let t = db.get_task(parse_id(&id)?)?;
            ship::diff_command(db, &t)?.status()?;
        }
        Cmd::Approve { id, message } => println!("{}", ship::approve(db, parse_id(&id)?, me, message.as_deref())?),
        Cmd::Push { policy } => {
            let project = ctx.require_project()?;
            if let Some(p) = policy {
                ship::set_policy(db, &project, &p)?;
                println!("{project}: push {}", if p == "manual" { "only when you run `cr push` (or P on the board)" } else { "right after each approval" });
            } else {
                let repo = db.project_path(&project)?.ok_or_else(|| anyhow!("no folder on record for {project}"))?;
                println!("{}", ship::push(&repo)?);
            }
        }
        Cmd::Files { id } => {
            let t = db.get_task(parse_id(&id)?)?;
            let files = refs::find(db, &t, &db.comments(t.id)?, &db.links(t.id)?);
            ctx.print(&files, || {
                if files.is_empty() {
                    return format!("no file mentions on CR-{}", t.id);
                }
                files.iter().enumerate().map(|(i, f)| format!("{:>2}  {}  {}\n", i + 1, f.label(), ctx.st.paint("2", &f.source))).collect()
            });
        }
        Cmd::Open { id, n } => {
            let t = db.get_task(parse_id(&id)?)?;
            let files = refs::find(db, &t, &db.comments(t.id)?, &db.links(t.id)?);
            let n = n.unwrap_or(1);
            let f = files.get(n.saturating_sub(1)).ok_or_else(|| anyhow!("CR-{} has {} file mention(s); see `cr files {}`", t.id, files.len(), t.id))?;
            refs::open(f, refs::base_dir(db, &t).as_deref())?;
        }
        Cmd::Usage { refresh, all } => {
            let (meters, age) = match (refresh, usage::cached(db)) {
                (false, Some((m, age))) if age < usage::REFRESH_SECS => (m, age),
                _ => {
                    let m = usage::fetch()?;
                    usage::store(db, &m)?;
                    (m, 0)
                }
            };
            let meters: Vec<_> = meters.into_iter().filter(|m| all || m.relevant()).collect();
            ctx.print(&meters, || {
                use usage::{dur, Verdict};
                let now = chrono::Utc::now().timestamp();
                let mut s = String::new();
                for m in &meters {
                    let code = if m.pct >= 85 { "31;1" } else if m.pct >= 60 { "33" } else { "32" };
                    let pace = m.pace(now);
                    let when = match (&pace, &m.resets) {
                        (Some(p), Some(r)) => format!("resets in {} ({r})", dur(p.left_secs)),
                        (None, Some(r)) => format!("resets {r}"),
                        _ => String::new(),
                    };
                    s += &format!("{:<9} {} {:>3}%   {}\n", m.short(), ctx.st.paint(code, &bar(m.pct)), m.pct, ctx.st.paint("2", &when));
                    let Some(p) = pace else { continue };
                    let mut line = format!("{} of the window gone", format!("{:.0}%", p.elapsed * 100.0));
                    match (p.verdict, p.ratio) {
                        (Verdict::JustReset, _) => line += " · just reset, too early to judge pace",
                        (v, Some(r)) => {
                            let (code, word) = match v {
                                Verdict::SlowDown => ("31;1", "slow down"),
                                Verdict::OnPace => ("33", "on pace"),
                                _ => ("32", "room to speed up"),
                            };
                            line += &format!(" · pace {} · {}", ctx.st.paint(code, &format!("{r:.2}×")), ctx.st.paint(code, word));
                            if let Some(h) = p.hits_limit_in {
                                line += &ctx.st.paint("31;1", &format!(" · at this rate you hit 100% in ~{}, {} before reset", dur(h), dur(p.left_secs - h)));
                            } else if v == Verdict::SpeedUp {
                                line += &format!(" · you could go ~{:.1}× faster and still make it", 1.0 / r);
                            }
                        }
                        _ => {}
                    }
                    s += &format!("          {line}\n");
                    if let (Some(left), Some(avg)) = (p.per_day_left, p.per_day_avg) {
                        s += &format!("          budget {} for the rest of the week (you've averaged {avg:.0}%/day; an even split is 14%/day)\n", ctx.st.paint("1", &format!("{left:.0}%/day")));
                    }
                }
                s += &ctx.st.paint("2", &format!("as of {} ago", fmt::ago(&chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp() - age, 0).map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string()).unwrap_or_default())));
                s
            });
        }
        Cmd::Chat { id, stop } => agent::open_chat(db, parse_id(&id)?, stop)?,
        Cmd::Ask { id, text } => {
            let id = parse_id(&id)?;
            let body = if text.is_empty() { read_stdin()? } else { text.join(" ") };
            db.add_comment(id, me, &format!("❓ {}", body.trim()))?;
            if db.get_task(id)?.agent_state.is_some() {
                db.set_agent_state(id, Some("needs_you"))?;
            }
            println!("asked on CR-{id}. End your run now; the answer arrives as your next message.");
        }
        Cmd::ChatRequest { id, text } => {
            let id = parse_id(&id)?;
            let body = if text.is_empty() { read_stdin()? } else { text.join(" ") };
            db.add_comment(id, me, &format!("💬 Chat requested: {}", body.trim()))?;
            if db.get_task(id)?.agent_state.is_some() {
                db.set_agent_state(id, Some("chat_requested"))?;
            }
            println!("chat requested on CR-{id}. End your run now; the human will open this session.");
        }
        Cmd::Agents { flags } => {
            if let Some(f) = flags {
                db.meta_set("agent_flags", &f)?;
                println!("agent flags: {f}");
                return Ok(());
            }
            let ts = db.agent_tasks()?;
            ctx.print(&ts, || {
                let mut s = if agent::paused(db) { ctx.st.paint("41;97;1", " ⛔ KILL SWITCH ON: no agents will run (cr resume --all) ") + "\n" } else { String::new() };
                s += &format!(
                    "watcher: {}   flags: {}\n",
                    if watch::watcher_alive(db) { ctx.st.paint("32", "running") } else { ctx.st.paint("2", "idle (starts automatically)") },
                    ctx.st.paint("2", &agent::flags(db))
                );
                if ts.is_empty() {
                    s += "no detached agents. Hand one a ticket with: cr assign <id>\n";
                }
                for t in &ts {
                    let st = t.agent_state.as_deref().unwrap_or("");
                    let painted = match st {
                        "needs_you" => ctx.st.paint("33;1", "❓ needs you"),
                        "chat_requested" => ctx.st.paint("35;1", "💬 wants chat"),
                        "running" => ctx.st.paint("36", "working"),
                        "queued" => ctx.st.paint("2", "queued"),
                        "chatting" => ctx.st.paint("32", "in chat"),
                        "paused" => ctx.st.paint("31", "⏸ paused"),
                        _ => ctx.st.paint("2", "idle"),
                    };
                    s += &format!("{:<8} {:<14} {}  {}\n", ctx.st.paint("1", &format!("CR-{}", t.id)), painted, t.title, ctx.st.paint("2", &format!("({})", t.project)));
                }
                s
            });
        }
        Cmd::Export { dir } => export(ctx, &dir)?,
        Cmd::Hook => {
            let p = git::install_hook()?;
            if let Some(project) = ctx.project()? {
                println!("installed {} (project: {project})", p.display());
            } else {
                println!("installed {}", p.display());
            }
        }
        Cmd::GitHook { event } => {
            if event == "post-commit" {
                for n in git::handle_post_commit(db)? {
                    println!("codered: {n}");
                }
            }
        }
    }
    Ok(())
}

fn move_many(ctx: &Ctx, ids: &[String], status: &str, message: Option<&str>) -> Result<()> {
    let db = &ctx.db;
    let mut out = vec![];
    for id in ids {
        let id = parse_id(id)?;
        let t = db.tx(|| {
            if let Some(m) = message {
                db.add_comment(id, &ctx.actor, m)?;
            }
            Ok(db.set_status(id, status, &ctx.actor)?)
        })?;
        out.push(t);
    }
    let tasks: Vec<_> = out.iter().map(|(_, t)| t.clone()).collect();
    ctx.print(&tasks, || {
        out.iter()
            .map(|(old, t)| {
                if *old == t.status {
                    format!("= {} (already {})\n", ctx.st.task_line(t, false), t.status)
                } else {
                    format!("{old} → {}\n", ctx.st.task_line(t, false))
                }
            })
            .collect()
    });
    Ok(())
}

fn epic_cmd(ctx: &Ctx, cmd: EpicCmd) -> Result<()> {
    let db = &ctx.db;
    match cmd {
        EpicCmd::Ls { all_projects } => {
            let project = if all_projects { None } else { ctx.project()? };
            let es = db.epics(project.as_deref())?;
            ctx.print(&es, || {
                if es.is_empty() {
                    return "no epics yet (they're created automatically by `cr add -e <key>`)".into();
                }
                es.iter()
                    .map(|e| {
                        let bar = progress_bar(e.done, e.total, 10);
                        let proj = if project.is_none() { format!("{:<14} ", e.project) } else { String::new() };
                        let closed = if e.status == "closed" { ctx.st.paint("2", " (closed)") } else { String::new() };
                        let title = if e.title == e.key { "" } else { e.title.as_str() };
                        format!("{proj}{:<16} {} {:>2}/{:<2} done  {:>2} open  {title}{closed}\n", ctx.st.paint("35", &e.key), bar, e.done, e.total, e.open)
                    })
                    .collect()
            });
        }
        EpicCmd::Add { key, title, description } => {
            let pid = db.ensure_project(&ctx.require_project()?, None)?;
            let title = title.join(" ");
            let t = (!title.is_empty()).then_some(title.as_str());
            db.update_epic(pid, &key, t, description.as_deref(), None)?;
            println!("epic {} ready", db::slug(&key));
        }
        EpicCmd::Edit { key, title, description } => {
            let pid = db.project_id(&ctx.require_project()?)?;
            db.update_epic(pid, &key, title.as_deref(), description.as_deref(), None)?;
            println!("epic {} updated", db::slug(&key));
        }
        EpicCmd::Close { key } => {
            let pid = db.project_id(&ctx.require_project()?)?;
            db.update_epic(pid, &key, None, None, Some("closed"))?;
            println!("epic {} closed", db::slug(&key));
        }
        EpicCmd::Reopen { key } => {
            let pid = db.project_id(&ctx.require_project()?)?;
            db.update_epic(pid, &key, None, None, Some("open"))?;
            println!("epic {} reopened", db::slug(&key));
        }
        EpicCmd::Show { key } => {
            let project = ctx.require_project()?;
            let e = db
                .epics(Some(&project))?
                .into_iter()
                .find(|e| e.key == db::slug(&key))
                .ok_or_else(|| anyhow!("no epic '{key}' in {project}"))?;
            let tasks = db.list_tasks(&Filter { project: Some(project), epic: Some(e.key.clone()), ..Default::default() })?;
            if ctx.json {
                println!("{}", serde_json::to_string(&serde_json::json!({"epic": e, "tasks": tasks}))?);
            } else {
                println!("{} {}  {} {}/{}", ctx.st.paint("1;35", &e.key), ctx.st.paint("1", &e.title), progress_bar(e.done, e.total, 20), e.done, e.total);
                if !e.description.is_empty() {
                    println!("{}", e.description);
                }
                for t in &tasks {
                    println!("{}", ctx.st.task_line(t, false));
                }
            }
        }
    }
    Ok(())
}

fn trigger_cmd(ctx: &Ctx, cmd: TriggerCmd) -> Result<()> {
    let db = &ctx.db;
    match cmd {
        TriggerCmd::Ls => {
            let ts = db.triggers()?;
            let alive = watch::watcher_alive(db);
            ctx.print(&ts, || {
                let mut s = format!(
                    "watcher: {}\n",
                    if alive { ctx.st.paint("32", "running") } else { ctx.st.paint("31", "not running (start it with `cr watch`)") }
                );
                if ts.is_empty() {
                    s += "no triggers. Try: cr trigger add review --preset review\n";
                }
                for t in &ts {
                    s += &format!(
                        "#{} {} on {}{} {}\n    {}\n",
                        t.id,
                        ctx.st.paint("1", &t.name),
                        ctx.st.status(&t.on_status, 0),
                        t.project.as_deref().map(|p| format!(" in {p}")).unwrap_or_default(),
                        if t.enabled { ctx.st.paint("32", "[on]") } else { ctx.st.paint("2", "[off]") },
                        ctx.st.paint("2", &t.command)
                    );
                }
                s
            });
        }
        TriggerCmd::Add { name, on, command, prompt, preset, only_project } => {
            let (mut on_s, mut cmd_s, mut prompt_s) = (on, command, prompt);
            match preset.as_deref() {
                Some("review") => {
                    on_s.get_or_insert_with(|| "review".into());
                    cmd_s.get_or_insert_with(|| watch::REVIEW_COMMAND.into());
                    prompt_s.get_or_insert_with(|| watch::REVIEW_PROMPT.into());
                }
                Some(p) => bail!("unknown preset '{p}' (available: review)"),
                None => {}
            }
            let on_s = normalize_status(&on_s.ok_or_else(|| anyhow!("--on <status> is required"))?)?;
            let cmd_s = cmd_s.ok_or_else(|| anyhow!("--command is required (or use --preset review)"))?;
            let id = db.add_trigger(&name, only_project.as_deref(), on_s, &cmd_s, prompt_s.as_deref().unwrap_or(""))?;
            println!("trigger #{id} '{name}' fires when a ticket enters {on_s}");
            println!("  command: {cmd_s}");
            if !watch::watcher_alive(db) {
                println!("  note: triggers only fire while `cr watch` is running");
            }
        }
        TriggerCmd::Rm { id } => {
            db.remove_trigger(id)?;
            println!("removed trigger #{id}");
        }
        TriggerCmd::On { id } => {
            db.set_trigger_enabled(id, true)?;
            println!("trigger #{id} on");
        }
        TriggerCmd::Off { id } => {
            db.set_trigger_enabled(id, false)?;
            println!("trigger #{id} off");
        }
        TriggerCmd::Fire { id, task } => {
            let trg = db.triggers()?.into_iter().find(|t| t.id == id).ok_or_else(|| anyhow!("no trigger #{id}"))?;
            let t = db.get_task(parse_id(&task)?)?;
            // A synthetic event keeps run bookkeeping unique.
            db.log(Some(t.id), &ctx.actor, "fire", &trg.name, None)?;
            let ev = db.max_event_id()?;
            let run = db.reserve_run(trg.id, ev, t.id)?.ok_or_else(|| anyhow!("already fired"))?;
            let mut child = watch::spawn(db, &trg, &t, run)?;
            println!("fired '{}' on CR-{} (pid {}), waiting…", trg.name, t.id, child.id());
            let status = child.wait()?;
            db.update_run(run, None, None, status.code(), true)?;
            let log = db.runs(1)?.into_iter().next().and_then(|r| r.log_path).unwrap_or_default();
            println!("finished: {status}  log: {log}");
        }
    }
    Ok(())
}

fn release_cmd(ctx: &Ctx, cmd: ReleaseCmd) -> Result<()> {
    let db = &ctx.db;
    let me = ctx.actor.as_str();
    let pick = |name: Option<String>| -> Result<db::Release> {
        match name {
            Some(n) => db.release_by_name(&n),
            None => db.open_release(),
        }
    };
    match cmd {
        ReleaseCmd::Show { name } => {
            let p = release::plan(db, pick(name)?)?;
            if ctx.json {
                let sql: Vec<_> = p.scripts.iter().map(|s| serde_json::json!({"task": s.task, "path": s.label})).collect();
                println!("{}", serde_json::to_string(&serde_json::json!({"release": p.release, "tasks": p.tasks, "sql": sql, "warnings": p.warnings, "transactional": p.transactional}))?);
                return Ok(());
            }
            println!(
                "{} {} · {} ticket(s) · {} SQL script(s)",
                ctx.st.paint("1;31", &format!("📦 release {}", p.release.name)),
                ctx.st.paint("2", &format!("({})", p.release.status)),
                p.tasks.len(),
                p.scripts.len()
            );
            for t in &p.tasks {
                let n = p.scripts.iter().filter(|s| s.task == t.id).count();
                let extra: Vec<String> = [(n > 0).then(|| format!("{n} sql")), (!t.deploy_notes.trim().is_empty()).then(|| "notes".to_string())].into_iter().flatten().collect();
                let tail = if extra.is_empty() { String::new() } else { ctx.st.paint("33", &format!("  [{}]", extra.join(", "))) };
                println!("{}{tail}", ctx.st.task_line(t, true));
            }
            for w in &p.warnings {
                println!("{}", ctx.st.paint("33", &format!("⚠ {w}")));
            }
            if p.tasks.is_empty() {
                println!("empty: approved tickets (y on the board, `cr approve`) land here");
            }
        }
        ReleaseCmd::Ls => {
            for r in db.releases(None)? {
                let shipped = r.shipped_at.as_deref().map(|s| format!("shipped {}", &s[..10])).unwrap_or_default();
                println!("{:<14} {:<8} {:>3} ticket(s)  {}", r.name, r.status, r.tickets, ctx.st.paint("2", &shipped));
            }
        }
        ReleaseCmd::Add { ids } => {
            let r = db.open_release()?;
            for id in ids {
                let id = parse_id(&id)?;
                db.release_add(id, r.id, me)?;
                println!("CR-{id} → release {}", r.name);
            }
        }
        ReleaseCmd::Rm { ids } => {
            for id in ids {
                let id = parse_id(&id)?;
                db.release_remove(id, me)?;
                println!("CR-{id} removed from its release");
            }
        }
        ReleaseCmd::Build { name, out, plain } => {
            let p = release::plan(db, pick(name)?)?;
            let dir = out.unwrap_or_else(|| release::out_dir(&p.release));
            let (sql, notes) = release::build(db, &p, &dir, !plain)?;
            println!(
                "📦 release {}: {} ticket(s), {} SQL script(s){}",
                p.release.name,
                p.tasks.len(),
                p.scripts.len(),
                if p.transactional { ", one transaction" } else { ", NOT one transaction" }
            );
            println!("   master SQL: {}", sql.display());
            println!("   runbook:    {}", notes.display());
            for w in &p.warnings {
                println!("{}", ctx.st.paint("33", &format!("   ⚠ {w}")));
            }
        }
        ReleaseCmd::Ship { message } => {
            let p = release::plan(db, db.open_release()?)?;
            if p.tasks.is_empty() {
                bail!("the open release is empty");
            }
            release::ship(db, &p, me, message.as_deref().unwrap_or(""))?;
            println!("🚢 release {} marked shipped ({} tickets). The next approval starts a new one.", p.release.name, p.tasks.len());
        }
        ReleaseCmd::Rename { name } => {
            let r = db.open_release()?;
            db.rename_release(r.id, &name)?;
            println!("release {} → {name}", r.name);
        }
    }
    Ok(())
}

fn bar(pct: u32) -> String {
    let filled = (pct.min(100) as usize * 20) / 100;
    format!("{}{}", "█".repeat(filled), "░".repeat(20 - filled))
}

fn progress_bar(done: i64, total: i64, width: usize) -> String {
    let filled = if total == 0 { 0 } else { (done as usize * width) / total as usize };
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

fn export(ctx: &Ctx, dir: &PathBuf) -> Result<()> {
    let db = &ctx.db;
    let tasks = db.list_tasks(&Filter::default())?;
    let mut n = 0;
    for t in &tasks {
        let pdir = dir.join(&t.project);
        std::fs::create_dir_all(&pdir)?;
        let mut md = format!(
            "---\nid: CR-{}\nproject: {}\nepic: {}\nstatus: {}\npriority: p{}\ntags: [{}]\ncreated: {}\nupdated: {}\nclosed: {}\n---\n\n# {}\n\n{}\n",
            t.id,
            t.project,
            t.epic.as_deref().unwrap_or(""),
            t.status,
            t.priority,
            t.tags.join(", "),
            t.created_at,
            t.updated_at,
            t.closed_at.as_deref().unwrap_or(""),
            t.title,
            t.body
        );
        let links = db.links(t.id)?;
        if !links.is_empty() {
            md += "\n## Links\n\n";
            for l in links {
                md += &format!("- {} `{}` {}\n", l.kind, l.reference, l.note);
            }
        }
        let comments = db.comments(t.id)?;
        if !comments.is_empty() {
            md += "\n## Comments\n";
            for c in comments {
                md += &format!("\n**{}** · {}\n\n{}\n", c.author, c.created_at, c.body);
            }
        }
        std::fs::write(pdir.join(format!("CR-{}.md", t.id)), md)?;
        n += 1;
    }
    println!("exported {n} tickets to {}", dir.display());
    Ok(())
}

const CLAUDE_MD_MARK: &str = "## Code Red (ticket system)";
const CLAUDE_MD: &str = r#"## Code Red (ticket system)

All my work is tracked in **Code Red**, a local ticket system driven by the `cr` CLI. "Ticket", "task", "make a ticket", "the board", "CR-12": that all means Code Red.
- At the start of a task, run `cr prime` once. It explains the commands and shows the state of this repo.
- "Make a ticket for X" → `cr add "X"` (use `-e <epic> -P p1 -t tag -b "details"` when useful). Several at once → pipe a list into `cr add`.
- Working on a ticket: `cr start <id>` first. When the code is ready for review, `cr review <id> -m "what changed"`. When it's done, `cr done <id> -m "summary"`. Put `CR-<id>` in commit messages.
- Leave decisions, findings and dead ends as `cr comment <id> "..."`. Future agents read those.
- Before fixing a bug, `cr search "<words>"` to find related past tickets, then comment on the old ticket.
- Before `cr review <id>`, write a test plan: `cr testplan <id> -` (unit tests, Playwright UI steps + expected results, manual checks).
- If prod needs anything (SQL migrations as committed .sql files, env/config, manual steps), write deploy notes: `cr deploynotes <id> -`. Never apply SQL to shared databases yourself.
- "Hand CR-12 to an agent" → `cr assign 12` (add `-w` for its own git worktree, `-m "..."` for instructions). It runs detached; comments steer it, `cr chat 12` opens its session live.
- Never `git push` unless the human explicitly asks: they review and push in batches (CI pipelines).
- Never work a ticket someone else has claimed. Don't mark tickets done unless the work is actually finished.
"#;

fn prime(ctx: &Ctx) -> Result<()> {
    let db = &ctx.db;
    let project = ctx.project()?;
    println!(
        r#"# Code Red: local ticket system (`cr`). You are `{me}`. Project: {proj}
IDs are global: CR-42 (or just 42). Statuses: inbox → todo → doing → review → done (+ blocked, dropped).
Find:    cr ls [-A all projects] [-s doing,review] [-e epic] [--mine] [-a include closed]
         cr show ID [--history]     cr search "words" (all projects; also finds commit hashes)
Create:  cr add "title" [-e epic] [-P p0..p3] [-t tag,tag] [-b "body"] [-s inbox]
Bulk:    cr add <<'EOF'
         ## epic-key               (heading = epic for items below)
         - Title [p1] #tag ~inbox  (inline: [pN] priority, #tag, @epic, ~status)
             indented lines = body
         EOF                       (or pipe a JSON array of {{title,body,priority,tags,epic,status}})
Work:    cr next (claim top todo) | cr start ID → cr comment ID "notes" → cr review ID -m "..." | cr done ID -m "..."
         cr block ID -m "why"   cr mv ID... STATUS   cr edit ID [--title|-b|--append|-P|-e|-t|--untag]
Commits: put CR-ID in the message to link it; "fixes CR-ID" closes it (after `cr hook` in the repo).
Rules:   don't work tickets claimed by others; comment your findings; add --json for machine output.
         Tickets tagged #manual are for the human: leave them alone unless asked."#,
        me = ctx.actor,
        proj = project.as_deref().unwrap_or("(none detected, pass -p NAME)")
    );
    if let Some(p) = &project {
        let tasks = db.list_tasks(&Filter {
            project: Some(p.clone()),
            statuses: OPEN_STATUSES.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        })?;
        let count = |s: &str| tasks.iter().filter(|t| t.status == s).count();
        println!(
            "\n## {p}: {} open ({} doing, {} review, {} blocked, {} todo, {} inbox)",
            tasks.len(),
            count("doing"),
            count("review"),
            count("blocked"),
            count("todo"),
            count("inbox")
        );
        let st = Style { on: false, me: ctx.actor.clone() };
        let active: Vec<_> = tasks.iter().filter(|t| matches!(t.status.as_str(), "doing" | "review" | "blocked")).collect();
        for t in &active {
            println!("{}", st.task_line(t, false));
        }
        let todo: Vec<_> = tasks.iter().filter(|t| t.status == "todo").take(8).collect();
        if !todo.is_empty() {
            println!("next up:");
            for t in todo {
                println!("{}", st.task_line(t, false));
            }
        }
    }
    Ok(())
}
