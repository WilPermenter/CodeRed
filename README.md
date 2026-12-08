# ▲ Code Red
[![No network](https://github.com/WilPermenter/CodeRed/actions/workflows/no-network.yml/badge.svg)](https://github.com/WilPermenter/CodeRed/actions/workflows/no-network.yml)

<img width="1080" height="786" alt="image" src="https://github.com/user-attachments/assets/5d61043e-38a4-4bfa-a520-3f03124e40be" />

A local ticket system for one human and many AI agents. A single `cr` binary does everything:
a fast CLI for agents, a live kanban board for you, and triggers that start agents when tickets move.
Everything stays on your machine in one SQLite file.

## Install

You need:
- **Claude Code** (`claude`), installed and logged in
- **git**
- **Rust** ([rustup.rs](https://rustup.rs)) and a C compiler (SQLite is bundled and built from source)
- **Linux or macOS.** Agent control uses Unix process groups and signals. On Windows, use WSL.

```sh
cargo install --git https://github.com/WilPermenter/CodeRed
```

That puts `cr` in `~/.cargo/bin`. If your shell can't find `cr`, add that folder to your `PATH`.

Then teach your Claude Code agents about it, once:

```sh
cr claude-md --install ~/.claude/CLAUDE.md
```

This appends a short Code Red section to your global CLAUDE.md (and leaves the file alone if it's already there).
New sessions pick it up. A session that was already open won't see it until you restart it, or tell it to run `cr prime`.

## Quick start

```sh
cd ~/code/my-app        # any git repo: it becomes a project automatically
cr                      # open the board (press ? for keys, q to quit)
```

1. **Make tickets.** Press `a` on the board, run `cr add "Fix login redirect [p1] #bug"`, or ask Claude to
   "make a ticket for X".
2. **Work them.** An agent in a Claude Code session claims one with `cr next` or `cr start 12`, then moves it to
   review when it's done. Or press `A` on a card (`cr assign 12`) to hand it to a detached agent with its own
   session. You steer it with comments.
3. **Review.** Cards in Review: `D` shows the diff, `y` approves, `c` sends it back with feedback.
4. **Ship.** Approved work piles up locally. Press `P` twice (or `cr push`) to push it all at once.
5. **Optional:** `cr hook` in a repo links commits that mention `CR-12` to that ticket.

## Everyday commands

```
cr                      the board (live: updates as agents work)
cr prime                agent briefing: commands + state of this repo
cr add "Fix X [p1] #bug @auth"
cr next / cr start 12 / cr review 12 -m "..." / cr done 12 -m "..."
cr comment 12 "..."     notes, decisions, dead ends: future agents read these
cr search "token refresh"      every project, comments and commit hashes included
cr help <command>       everything else
```

## Updating and uninstalling

```sh
cargo install --git https://github.com/WilPermenter/CodeRed --force   # update; the watcher restarts on the new binary
cargo uninstall codered                                              # remove the binary
rm -rf ~/.codered                                                    # remove every ticket (the database lives here)
```

## Configuration

| Setting | What it does |
|---|---|
| `CODERED_HOME` | Where the database lives (default `~/.codered`) |
| `CR_AGENT` / `--as NAME` | Act as this identity instead of the auto-detected one |
| `CR_CLAUDE` | Path to the `claude` binary, if it isn't on your `PATH` |
| `CR_EDITOR`, then `EDITOR` | Editor for opening files and long text (falls back to `hx`) |
| `cr agents --flags "..."` | Permissions for detached agents (default `--permission-mode acceptEdits` with Read/Edit/Write/Grep/Glob/Bash) |
| `cr push --policy on-approve` | Push after every approval in this repo instead of batching |

## Privacy

Code Red collects nothing. It has no networking code at all: no telemetry, no analytics, no update checks, no
server of its own. Your tickets live in `~/.codered/` and never leave your machine through `cr`.

The only network traffic comes from the programs it starts for you:
- **`claude`**, for agents, talks to Anthropic exactly as it does when you run it yourself.
- **`git push`** goes to your own remote, and only when you press `P` or run `cr push`.
- **Triggers** run shell commands that you write.

Don't take our word for it:

```sh
unshare -rn cr ls        # run cr with the network switched off: everything works
grep -rnE 'std::net|TcpStream|UdpSocket' src                       # no socket code
grep -E '^name = "(reqwest|hyper|ureq|curl|tokio|rustls)"' Cargo.lock  # no network crates
```

The [No network](.github/workflows/no-network.yml) check runs on every push. It fails the build if a
networking, TLS or telemetry crate enters the dependency tree ([`deny.toml`](deny.toml)) or socket code appears in
`src/`, and it runs `cr` with the network switched off.

---

# Features

- [How it fits together](#how-it-fits-together)
- [Bulk add](#bulk-add)
- [Detached agents](#detached-agents-talk-to-them-through-tickets)
- [Review and pushing](#review-and-pushing)
- [Test plans and testing agents](#test-plans-and-testing-agents)
- [Kill switch](#kill-switch)
- [Triggers](#triggers-agents-that-react-to-the-board)
- [Git](#git)
- [Releases and deploy notes](#releases-and-deploy-notes)
- [Files in tickets](#files-in-tickets)
- [Usage meters](#usage-meters)
- [Board keys](#board-keys)
- [Backups and size](#backups-and-size)

## How it fits together

- **One database** at `~/.codered/codered.db` (SQLite, WAL) holds every project. Set `CODERED_HOME` to move it.
- **Projects are automatic.** The git repo you're in is the project (worktrees count as their main repo). Use `-p name` anywhere else.
- **IDs are global:** `CR-42` means the same ticket everywhere, in commits too.
- **Statuses:** `inbox → todo → doing → review → done`, plus `blocked` and `dropped`.
- **Epics** group tickets in a project. They're created on first use (`-e auth`, `@auth`, or a `## auth` heading in a bulk list).
- **Identity is automatic.** Each Claude Code session gets its own identity, so two agents can't claim the same ticket. When a session ends, its claims count as stale and anyone can take the ticket over. `cr unclaim 12` gives a claim up. You show up as `you`. Override with `--as NAME` or `CR_AGENT`.

## Bulk add

```
cr add <<'EOF'
## auth
- Fix token refresh race [p1] #bug
    Indented lines become the description.
- Add logout endpoint ~inbox
## billing
- Stripe webhook retries @payments #backend
EOF
```

Inline tokens: `[p0]`..`[p3]` priority, `#tag`, `@epic`, `~status`. A JSON array of
`{title, body, priority, tags, epic, status}` works too.

## Detached agents (talk to them through tickets)

```
cr assign 12 [-w] [-m "use the v2 API"]   # agent-12 gets its own Claude session and starts working
cr comment 12 "actually, skip gzip"       # it resumes with just that comment
cr chat 12                                # open its session live, like /resume; exit → detached again
cr agents                                 # who's working, who needs you
```

Each agent's final message for a run is posted to the ticket as its reply. Agents can `cr ask` a short question
(the card shows ❓ needs you) or `cr chat-request` when they need a real conversation (💬 wants chat).
`-w` puts the agent in its own git worktree on branch `cr-12`, so several agents can work in one repo without
stepping on each other.

Token use: the watcher (plain Rust) does all the waiting, so an idle agent costs nothing. A resume sends only
comments the agent hasn't seen: never the whole thread, never its own replies. A burst of comments is batched into
one run. The watcher starts itself in the background when needed (log: `~/.codered/watch.log`).
Agent permissions come from `cr agents --flags "..."`. The default is `--permission-mode acceptEdits` with Read/Edit/Write/Grep/Glob/Bash.

## Review and pushing

When an agent is done it moves the ticket to Review. On the board:
- `D` shows the diff: the agent's worktree branch against your checkout, or every commit that mentions the ticket.
- `y` approves it: marks it done and wraps up the agent. For worktree agents it also merges `cr-12`, removes the worktree and deletes the branch. A merge conflict aborts cleanly and nothing changes.
- `c` sends it back with feedback instead.

Nothing pushes by itself. Agents can't push: their instructions forbid it and `git push` is blocked in their
permissions. Approved work piles up locally, and the header shows `↑5 master (P)`. Press `P` twice (or `cr push`) to ship it all
in one push, so your pipelines run once. To push after every approval in a quiet repo, run `cr push --policy on-approve` there.

## Test plans and testing agents

Before an agent moves a ticket to Review it must write a test plan (`cr testplan 12 -`). `cr review` refuses agents
without one. The plan lists unit tests to run or add, Playwright UI scenarios (steps → expected result), and manual
checks. It shows up in the ticket view.

You review it, then decide whether it's worth running:
- `T` edits the plan (big text box, Ctrl+E for your editor).
- `t` shows the plan one last time. Enter starts a fresh testing agent that carries it out: it runs unit tests,
  drives Playwright using the repo's own config, and adds missing tests if the plan asks. It never changes app code or pushes.
- The verdict lands on the card (🧪✓ / 🧪✗ / 🧪? blocked) with a report comment: each plan item, the evidence, and paths to traces.

Bot comments (testers, review triggers, git) never wake a dev agent. To send failures back, comment yourself, e.g. "fix the test failures above".
CLI: `cr testplan 12`, `cr test 12 [-m "only the login flow"]`.

## Kill switch

`K` on a card (or `cr stop 12`) interrupts that agent and pauses it. Comments won't wake it until `A` / `cr resume 12`.
`!` twice (or `cr stop --all`) kills every running agent and trigger command, including the processes they started,
and pauses everything. The header shows ⛔ AGENTS PAUSED until you press `!` twice again or run `cr resume --all`.

## Triggers (agents that react to the board)

```
cr trigger add review --preset review   # code-review agent whenever a ticket enters "review"
cr watch                                # run the engine (keep it open in a terminal tab)
cr runs                                 # what fired, exit codes, log files
```

A trigger is a shell command run in the project's folder with `$CR_TASK_ID`, `$CR_PROJECT`, `$CR_PROMPT` and `$CR_AGENT` set.
The `review` preset runs `claude -p "$CR_PROMPT" --allowedTools "Read,Grep,Glob,Bash"`. The agent reads the ticket and the linked commits,
runs the tests, comments a PASS or CHANGES NEEDED verdict, and moves the ticket to done or back to todo.
Tickets tagged `#manual` (press `m` on the board) are skipped by triggers and by `cr next`.
Several watchers can run at once without double-firing.

## Git

`cr hook` installs a post-commit hook in the current repo. After that, a commit with `CR-12` in the message is linked to the ticket,
and `fixes CR-12` / `closes CR-12` also closes it. `cr search <hash>` finds the ticket for a commit, so `git blame` → commit → ticket works.

## Releases and deploy notes

Each ticket can carry **deploy notes** for prod: SQL to run, env/config changes, manual steps, ordering, rollback.
Agents write them before review (`cr deploynotes 12 -`), and `N` on the board edits them.

**SQL scripts are found automatically**: `.sql` files mentioned in the ticket or its notes, or changed by commits
that reference it (`CR-12` in the message, no hook needed). Adjust with `cr sql 12 add <path>` / `cr sql 12 rm <path>`.

Approving a ticket (`y`) puts it in the **open release**. One release can span repos. `R` on the board (or `cr release`) shows it:
- **build** writes `~/.codered/releases/<name>/release.sql` and `RELEASE.md`. `release.sql` is one master script with every
  ticket's SQL in order, a header per file, `\set ON_ERROR_STOP on`, and a single BEGIN/COMMIT so a failure rolls everything back.
  `RELEASE.md` is the runbook: back up → run the master SQL → push each repo (with its ↑N) → per-ticket steps → mark shipped.
- **warnings**: `DROP TABLE/COLUMN`, `TRUNCATE` → back up first. `CONCURRENTLY`, `ALTER TYPE … ADD VALUE`, or a script with
  its own BEGIN/COMMIT → the master script is *not* wrapped in a transaction, and it says so.
- **ship** marks the release deployed and stamps every ticket "🚢 released in …". The next approval starts a new release.

CLI: `cr release [show|ls|add|rm|build [--plain] [--out DIR]|ship|rename v1.4]`.

## Files in tickets

Paths mentioned in a ticket, its comments or its linked commits (`src/db.rs:142`, `` `util.rs` ``, `a.ts#L20`) are
picked up when they're real files in the ticket's folder. In the ticket view press `1`-`9` to open one at its line,
or `f` for the list. It uses `$CR_EDITOR`, then `$EDITOR`, then `hx`. From the shell: `cr files 12`, `cr open 12 2`.

## Usage meters

The header shows your plan usage (the `/usage` numbers) with a countdown to each reset and a pace verdict: usage share ÷ time share,
so 1.0× means you will hit exactly 100% at reset. Above 1.05× says slow down, below 0.85× says you have room to push, and an imminent
session limit takes priority. Refreshed every 10 minutes and right after a reset. `claude -p /usage` is answered
locally without a model call, so it costs no tokens. `cr usage` prints the detail.

## Board keys

`h j k l` move · `H L` move ticket between columns · `Enter` open · `a` add · `s` start · `d` done · `b` block ·
`c` comment · `N` deploy notes · `R` release · `f` files · `K` stop agent · `!!` kill switch · `A` assign agent (`W` in a worktree) · `o` open agent chat · `+ -` priority · `m` manual · `p` project · `e` epic · `/` filter · `v` activity · `?` help · `q` quit

**Comment box:** multi-line. Enter adds a new line, Ctrl+S sends, Ctrl+E opens the text in your editor, and Esc keeps the draft for next time.

## Backups and size

Tickets are text, so the database stays small: tens of MB after years of heavy use. Search uses an FTS5 index,
so it stays fast at any size. `cr export ~/some-git-repo/tickets` writes everything out as markdown if you want
a git-tracked snapshot.

## Building from a clone

```sh
git clone https://github.com/WilPermenter/CodeRed && cd CodeRed
cargo install --path .
```
