# ▲ Code Red

A local ticket system for one human and many AI agents. A single `cr` binary does everything:
a fast CLI for agents, a live kanban board for you, and triggers that start agents when tickets move.

```
cr                      the board (live: updates as agents work)
cr prime                agent briefing: commands + state of this repo
cr add "Fix X [p1] #bug @auth"
cr next / cr start 12 / cr review 12 -m "..." / cr done 12 -m "..."
cr search "token refresh"      every project, comments and commit hashes included
```

## How it fits together

- **One database** at `~/.codered/codered.db` (SQLite, WAL) holds every project. Set `CODERED_HOME` to move it.
- **Projects are automatic.** The git repo you're in is the project (worktrees count as their main repo). Use `-p name` anywhere else.
- **IDs are global:** `CR-42` means the same ticket everywhere, in commits too.
- **Statuses:** `inbox → todo → doing → review → done`, plus `blocked` and `dropped`.
- **Epics** group tickets in a project. They're created on first use (`-e auth`, `@auth`, or a `## auth` heading in a bulk list).
- **Identity is automatic.** Each Claude Code session gets its own identity, so two agents can't claim the same ticket. When a session ends, its claims count as stale and anyone can take the ticket over. You show up as `you`. Override with `--as NAME` or `CR_AGENT`.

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

## Git

`cr hook` installs a post-commit hook in the current repo. After that, a commit with `CR-12` in the message is linked to the ticket,
and `fixes CR-12` / `closes CR-12` also closes it. `cr search <hash>` finds the ticket for a commit, so `git blame` → commit → ticket works.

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

## Board keys

`h j k l` move · `H L` move ticket between columns · `Enter` open · `a` add · `s` start · `d` done · `b` block ·
`c` comment · `A` assign agent (`W` in a worktree) · `o` open agent chat · `+ -` priority · `m` manual · `p` project · `e` epic · `/` filter · `v` activity · `?` help · `q` quit

## Agents

`cr claude-md` prints a CLAUDE.md section that teaches agents all of this. Install it once, globally:

```
cr claude-md --install ~/.claude/CLAUDE.md
```

## Backups and size

Tickets are text, so the database stays small: tens of MB after years of heavy use. Search uses an FTS5 index,
so it stays fast at any size. `cr export ~/some-git-repo/tickets` writes everything out as markdown if you want
a git-tracked snapshot.

## Build

```
cargo install --path .
```
