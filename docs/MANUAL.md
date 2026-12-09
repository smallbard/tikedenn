# Tikedenn manual

How to use and run Tikedenn: the task workflow, the web app, the agents API,
the `tkd` CLI and its worker. For an overview, see the [README](../README.md).

- [Task workflow](#task-workflow)
- [Spec-driven development](#spec-driven-development)
- [Web app](#web-app)
- [Agents API and MCP](#agents-api-and-mcp)
- [`tkd` CLI](#tkd-cli)
- [Worker](#worker)
- [Prompt injection: what reaches the agent's prompt](#prompt-injection-what-reaches-the-agents-prompt)
- [Running the server](#running-the-server)
- [Development](#development)

## Task workflow

```
draft ──human──▶ todo ──agent──▶ progress ──agent──▶ review ──human──▶ deploy ──worker──▶ done
                  ▲                                    │
                  └───── human: "request changes" ─────┘
```

- **draft**: task being written (human).
- **todo**: ready for an agent.
- **progress**: claimed by an agent (renewable lease, 60 min by default); an
  abandoned task (expired lease) can be taken over.
- **review**: the agent pushed its branch and attached a report; the human
  reads the diff and **approves** (→ deploy) or **requests changes** (→ todo,
  the feedback goes to the task log, which the next agent reads). Approving
  freezes the reviewed commit of the branch (recorded in the task log): from
  the diff page, the approval is refused if the branch moved since the page
  was loaded.
- **deploy**: the worker merges the approved commit into the base branch
  (refused — back to review — if the branch no longer points to it: commits
  pushed after the approval were not reviewed), pushes, then
  runs `publish <name>`; success → **done**, failure → back to review with the
  exit status (the publish output, which describes the publication host, is
  never copied to the board: `tkd logs <id> --deploy` on the worker's
  machine). On a **merge conflict**, the project's agent is first asked to
  rebase the branch onto the base (conflict resolution, tests, push
  `--force-with-lease`); the task then goes back to review with its report, so
  that the resolution is read before approving again.

### What agents may do

An agent can neither move a task from draft to todo nor approve a review:
these transitions are reserved for humans (enforced by the server). An agent
can only edit a task (fields, branch, project) in todo, progress or review,
and cannot move a task to or from a project reserved for humans
(`agent: none`). Changing the branch of a task drops its approved commit.

To take a task out of progress (→ review or todo) or out of deploy (→ done or
review), an agent must hold its claim (`tkd claim`, or the claim it got by
moving the task from todo to progress): a task a human moved to progress, or
an approved task nobody claimed, cannot be submitted or closed by any token.

State changes and releases are conditional on the state and claim the server
just read: if another human or agent acted in between (e.g. sent the task
back to todo, or claimed it), the request fails with a conflict (HTTP 409);
approving and requesting changes likewise only act on a task still in review.

### Questions from agents

When the specification is ambiguous, an agent does not guess: it asks a
**blocking question** (`tkd ask <id> -m …`, MCP `ask_question`, `POST
/api/v1/tasks/{id}/question`) on the task it holds. The question is recorded in
the log, the task goes back to *To do* with a ❓ badge, and no agent takes it
until a human answers from the task page (*Answer*, `POST /tasks/{id}/answer`).
The **To answer** counter of the navigation bar lists the questions waiting
(tasks in draft or todo); ntfy notifies them. The answer (and the question it
answers) reaches the next agent's prompt.

### Processing order

The *To do* column follows the agents' **processing order**: ready tasks
first, then tasks waiting for their dependencies, placed after them (rank and
"next" badge). A task **inherits the priority** of the tasks waiting for it
("urgent ↑ #42"); among tasks of the same effective priority, the oldest
comes first. Dependencies block the claim until they are done.

*Draft* shows ready drafts then waiting ones, each by priority then newest
first.

## Spec-driven development

Specs live **in the project's repository**, not in Tikedenn's database: one
folder per feature under the project's *specs folder* (`specs/` by default),
in the [GitHub Spec Kit](https://github.github.com/spec-kit/) layout:

```
specs/
  constitution.md          # optional: principles of the project (or .specify/memory/constitution.md)
  001-export-csv/
    spec.md                # what and why: user stories, FR-001…, SC-001…
    plan.md                # how: architecture, files, data model, tests
    tasks.md               # optional: Spec Kit task list (input of a breakdown)
    research.md, data-model.md, contracts/   # optional
```

A task refers to a spec by its folder (**spec** field, `spec_ref`) and has a
**kind**, which sets the worker's instructions:

| Kind | The agent… | Result |
|------|-----------|--------|
| `implement` (default) | codes; updates the spec in the same branch if it has to diverge | branch → review → merge and publish |
| `specify` | writes or revises `spec.md` (what and why; creates `specs/NNN-name` and records it if the task has no spec yet) | branch → review → merge (**a merged spec is an approved spec**), nothing published |
| `plan` | writes `plan.md` from the spec and the code | branch → review → merge, nothing published |
| `breakdown` | reads the spec and the plan (and `tasks.md`) and creates the implementation tasks in **draft**, with dependencies and acceptance criteria citing the requirement ids they cover | no branch; approving the review finishes the task |

The typical flow: create a *specify* task → review the spec diff and approve
(merged) → *Plan* → approve → *Break down* → triage the created drafts → the
agents implement them. Each step is a normal task, so each one goes through a
human review. Agents ask blocking questions instead of guessing (see
[Questions from agents](#questions-from-agents)).

**Specs page** (`/projects/{id}/specs`, link *Specs* on the Projects page):
the specs of the base branch (title from `spec.md`, files, tasks per state),
the specs only referenced by tasks (not merged yet), the constitution. A
spec's page shows `spec.md`, `plan.md` and the other documents rendered
(mermaid included) — from the base branch, or from the branch of its task
while it is not merged —, its tasks, the **requirements coverage** (each
`FR-xxx`, `SC-xxx`, `USn` of `spec.md` and the implementation tasks citing it
in their title, description or acceptance criteria) and buttons to create the
next tasks (revise, plan, break down, implement). The repository is read
through the diff's cached clone (same token, same checks).

On the **diff page**, a task attached to a spec shows a banner: an
implementation branch that changes the spec (to be reviewed first), or a
specify / plan branch that does not touch its spec folder.

## Web app

### Accounts

- **Registered users only** (Argon2; server-side sessions that expire after
  30 days and are revoked on logout, password reset or account deletion).
  Public pages: the presentation (`/`), `/login`, `/logout`, and `/register`
  unless `REGISTRATION=0`.
- **Administration**: on first start, an `admin` account is created with a
  random password printed on the console; `/admin/users` resets passwords and
  deletes accounts.

### Board

- **Shared** by all users, filterable by project: priority, dependencies
  ("blocked by #12"), agent holding the task, branch. Drag and drop between
  columns.
- **Refreshed automatically** every 20 s while the tab is visible, and as soon
  as it becomes visible again; nothing is redrawn when the board has not
  changed. If the session has expired, the page goes to the login form and
  comes back to the board afterwards.
- Hovering a card highlights its dependencies and the tasks waiting for it.
- **Suspend agents** (button above the board): agents finish their current
  tasks and deployments go on, but no `todo` task is taken until the
  suspension is lifted (banner shown to everyone).
- On mobile, a single column is shown, picked from a drop-down list
  (*To review* by default).

### Tasks

Description and **acceptance criteria** in Markdown (mermaid diagrams,
Preview / Edit tabs), priority, dependencies, git branch, **kind** and
**spec** (see [Spec-driven development](#spec-driven-development)),
attachments (SQLite BLOB, 10 MB max) and **log** (comments, agent reports,
reviews, state changes, deployment logs, agents' questions and their
answers).

### Review and the diff page

On the task page and on the **diff** page (branch vs base since the fork
point, cached clone per project): *Approve* / *Request changes* panel. The
"To review" badge in the navigation counts the tasks waiting for a review.

Computing a diff can take a while (fetch, analyses): clicking *Diff* opens a
progress window with a *Cancel* button, and the page opens once the diff is
ready.

The diff page analyses the code added by the branch: **summary cards** (worst
complexity, duplication rate, security findings by severity) sit above four
tabs — a card opens its tab:

- **Complexity** (default): every touched function with its cyclomatic and
  cognitive (SonarSource) complexity and the change from the base branch
  (Rust, Go, JS/TS, C-like languages, Python);
- **Duplicated code**: blocks of added code identical or very close
  (identifiers and literals aside) to code elsewhere in the branch or the
  repository;
- **Security (SAST)**: pattern rules on the added lines — hard-coded secrets
  (masked), SQL / shell injection, `eval`, XSS sinks, unsafe deserialization,
  disabled TLS checks, weak crypto… with severity and CWE. A line whose
  comment contains `nosec`, `sast-ignore` or `NOSONAR` is skipped, a file
  with a `sast-ignore-file` comment too; the card and tab list what was
  skipped and why (markers, lockfiles / minified / vendored files, lines over
  1000 characters, diffs too large to analyze);
- **Diff**: the files with syntax highlighting.

Clicking a row **expands** it: the code concerned (highlighted, added lines
marked, copies side by side for duplicates) with its **review comments** and a
form to add one (no page reload). Comments go to the task log with their
location, so the agent reads them when the task comes back. Location links
open the Diff tab on the line concerned.

The analysis is lexical (no parser): approximate, and SAST findings are to be
confirmed by reading the code.

### Projects

Shared by all users:

- **git repository**, plus a personal token for a private https repository —
  the token is only ever sent over https; repositories whose host resolves to
  loopback, private or link-local addresses are refused, when saved and again
  before each fetch;
- **base branch** (main/master by default);
- **`publish` name**: the deploy step runs `publish <name>` after merging;
- **agent**: the worker's default, Claude Code, pi, or *None* — a project
  reserved for humans (to-do list…), whose tasks no agent can take or move;
- **specs folder**: where the specs live in the repository (`specs` by
  default).

### Agents page

`/settings/tokens`: API tokens per agent (read-only or read/write scope; only
the SHA-256 is stored, the token is shown once) and setup instructions.

### Notifications

Via ntfy (optional): task to review, deployment failed or done — see
[Running the server](#running-the-server).

## Agents API and MCP

`Authorization: Bearer tkd_…` (token created on the Agents page).

| Method | Route | Role |
|--------|-------|------|
| GET  | `/api/v1/me` | token identity |
| GET  | `/api/v1/projects[?repo=URL]` | projects (or the one whose repository matches) |
| GET  | `/api/v1/tasks[?status=&project=]` | list |
| POST | `/api/v1/tasks` | propose a task (created in draft) |
| GET  | `/api/v1/tasks/{id}` | full task with its log |
| PATCH| `/api/v1/tasks/{id}` | update the given fields: `title`, `description`, `acceptance`, `project`, `priority`, `branch`, `depends_on`, `kind`, `spec_ref` |
| POST | `/api/v1/tasks/claim-next` | `{"projects": [], "status": "todo"\|"deploy"}` → claimed task, or 204 |
| POST | `/api/v1/tasks/{id}/claim` | claim / renew the lease (`"status"`: only if the task is still in that state) |
| POST | `/api/v1/tasks/{id}/release` | give the task back |
| POST | `/api/v1/tasks/{id}/move` | `{"status", "note"}` |
| POST | `/api/v1/tasks/{id}/comments` | `{"body", "kind"}` |
| POST | `/api/v1/tasks/{id}/question` | `{"body"}`: blocking question on a task you hold (→ todo until a human answers) |
| PUT  | `/api/v1/tasks/{id}/files/{name}` | attach a file (raw body) |
| GET  | `/api/v1/files/{id}` | download an attachment |

**MCP**: the same operations on `POST /mcp` (streamable HTTP transport,
stateless), for Claude Code:

```sh
claude mcp add --transport http tikedenn https://tikedenn.smallbard.com/mcp \
    --header "Authorization: Bearer tkd_…"
```

## `tkd` CLI

```sh
cargo install --path cli                         # installs tkd
tkd login --url https://tikedenn.smallbard.com     # asks for the token (tkd_…) without displaying it
tkd install-skill                                # tikedenn skill for Claude Code and pi
```

Agent commands: `tkd next`, `tkd show <id>`, `tkd claim <id>`,
`tkd comment <id> -m …`, `tkd ask <id> -m <question>`,
`tkd submit <id> -m <report>` (pushes the branch if
needed, then moves to review), `tkd release`, `tkd create` and `tkd update`
(`--kind`, `--spec` for spec-driven tasks),
`tkd attach`, `tkd list`… (`--json` everywhere, `tkd --help`). Inside a
repository, `tkd next` and `tkd list` are limited to the project whose
`origin` remote matches.

The `tikedenn` skill (`agents/tikedenn/SKILL.md`, installed by
`tkd install-skill` in `~/.claude/skills` and `~/.pi/agent/skills`) teaches an
agent this protocol.

## Worker

`tkd worker [--agent claude|pi] [--max-parallel N] [--project P] [--no-deploy|--deploy-only] [--once]`

### What it does

1. Finds the projects' local clones: explicit path (`[projects]` in the
   config), otherwise the folder under `repos_root` (default `~/Repos`) whose
   `origin` matches the project's repository. Projects whose agent is *None*
   are skipped.
2. Takes the `todo` tasks of these projects (effective priority — inherited
   from the tasks waiting for them — then age, skipping blocked tasks; none
   while agents are suspended from the board), creates a **git worktree per
   task** on its branch (`task/<id>-<slug>`), runs the project's agent
   (otherwise the one from `--agent` / the config) with the task and the
   protocol, and renews the lease while it works.
3. If the agent stops without submitting: its commits are pushed to the
   task's branch and the task moves to review with the end of its output.
   - **Worker stopped while an agent was working** (Ctrl-C, restart…): on the
     next start, then on every round, the worker first resumes its
     interrupted tasks — in progress, claimed with its token, whose worktree
     exists on the machine and that no live worker is handling (marker
     `~/.cache/tikedenn/running/task-<id>` holding the pid). The agent
     restarts in the same worktree, warned that some work may already be
     there.
   - **Usage limit** ("You've hit your session limit", rejected
     `rate_limit_event`) or an agent that stops within 2 min without
     producing anything: the task goes back to **todo** (not review: there is
     nothing to read), the worktree is kept (the next agent is told about the
     uncommitted changes) and the worker pauses the agents until the limit
     resets (otherwise 15 min) instead of draining the queue; deployments go
     on.
4. Deploys approved tasks: `--no-ff` merge of the approved commit (the remote
   branch must still point to it) in a detached worktree, push of the base,
   `publish <name> --repo <worktree>` (always the deployment worktree, at the
   pushed commit: the user's clone is never touched; a publish failure after
   the push is reported as "merged and pushed, publish failed", not as a
   failed deploy). The publish log stays local (`tkd logs <id> --deploy`),
   only the outcome goes to the task.
   - **Merge conflict**: the rebase is handed to the agent (task worktree,
     reset to the approved branch), checked by the worker (the pushed branch
     must contain the base; it pushes a local unpushed rebase itself), then
     back to review with the report or the failure.
5. Keeps the machine clean — see [Machine hygiene](#machine-hygiene).

Excerpts of an agent's log posted to the board (end of the log when it stops
without submitting, rebase report) are short and have their secrets masked:
API tokens, private keys, JWTs, `PASSWORD=` / `KEY=` values and `env` output,
URL credentials, `Bearer` headers, IP addresses, `user@host`. The full log
stays local: `tkd logs <id>`.

### Machine hygiene

- Each agent gets `<worktree>/.tikedenn-tmp` as its temporary folder
  (`TIKEDENN_TMP`, `TMPDIR`; ignored by git, emptied at the end of the
  session) instead of `/tmp`, and `<worktree>/.tikedenn-cache` for build
  outputs (`TIKEDENN_CACHE`, `CARGO_TARGET_DIR=…/target`), kept between the
  task's sessions so that a rebase or a new review round does not rebuild
  from scratch.
- With `sccache` installed, `RUSTC_WRAPPER=sccache` shares compiled crates
  between worktrees (`sccache_size`, default 20G).
- `cargo_debug` (default `line-tables-only`, empty = the project's setting)
  sets `CARGO_PROFILE_DEV_DEBUG` / `CARGO_PROFILE_TEST_DEBUG` for much smaller
  test binaries that keep line numbers in backtraces.
- `cargo_incremental` (default `false`) sets `CARGO_INCREMENTAL=0`, which
  saves about 24 GB per worktree (and lets sccache cache the project's own
  crates) at the cost of slightly slower rebuilds of the changed code.
- Processes the agent left running (test servers…) are stopped when it exits
  and listed in the task log.
- Every hour, the worktrees of done or deleted tasks are removed, and the
  build cache of a worktree unused for `cache_max_idle_days` (default 7,
  0 = never) is purged. A build cache over `cache_max_gb` (default 30,
  0 = no limit) is emptied at the start of a session or at the hourly
  cleanup, since cargo never removes stale outputs.

### Configuration

`~/.config/tikedenn/config.toml` (see the header of `cli/src/config.rs`):
agent commands (`claude_command`, `pi_command`, with `{prompt}`),
`max_parallel`, `agent_timeout_minutes`, `work_dir` (worktrees and logs,
default `~/.cache/tikedenn`), `publish_command`, and the options of the
[machine hygiene](#machine-hygiene) section.

By default Claude Code runs with `--dangerously-skip-permissions` (no
permission prompts: it can run tests and builds in its worktree, but also any
command with the user's rights — keep it to a trusted machine). To restrict
it:

```toml
claude_command = ["claude", "-p", "{prompt}", "--permission-mode",
                  "acceptEdits", "--allowedTools", "Bash(git:*),Bash(tkd:*)"]
```

### Starting with the machine (systemd user service)

`tkd worker` only runs while it is started. To start it with the machine,
install the provided user service (under your own account, to keep your git /
SSH credentials and your `tkd` configuration):

```sh
tkd login --url https://…                       # first: otherwise the service fails in a loop
cp cli/deploy/tikedenn-worker.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now tikedenn-worker
sudo loginctl enable-linger "$USER"             # start at boot, even without an open session
```

- Worker logs: `journalctl --user -u tikedenn-worker -f`; each agent's
  output: `~/.cache/tikedenn/logs/`, live with `tkd logs <id> -f`
  (`tkd logs` lists recent logs, `--deploy` for the deployment one). Claude
  Code runs with `--output-format stream-json` (added automatically when the
  configuration sets no format): each message, tool call and result becomes
  a line timestamped from the start.
- Options (`--agent pi`, `--max-parallel 2`, `--no-deploy`…): on the
  `ExecStart` line, or in `[worker]` of `~/.config/tikedenn/config.toml`.
- The service's `PATH` must contain `tkd`, `claude`, `publish` and, for pi,
  node's `bin` folder (nvm); SSH pushes need a passphrase-less key or an SSH
  agent reachable by the service.
- `systemctl --user stop tikedenn-worker` also kills running agents: their
  tasks become available again when the lease expires (30 min).
- With `--dangerously-skip-permissions` (the default), these are agents
  without guardrails running permanently: keep them to a trusted machine.

## Prompt injection: what reaches the agent's prompt

The worker's agent runs commands on its machine (with
`--dangerously-skip-permissions`, any command), driven by the task text: the
board only lets an agent start from content a human has validated.

- **Validation** is a human step: creating a task in *To do*, moving it from
  *Draft* to *To do*, requesting changes or approving in review. Every
  account of the board can validate: only give accounts to people you trust
  to run code on the workers.
- **Specification** (title, description, acceptance criteria): edited by a
  human, it is validated by that edit. An agent (API token, MCP) that changes
  it on a *To do* task sends the task back to *Draft* until a human moves it
  to *To do* again; on a task in progress, only the agent holding its claim
  can change it; in review, the next step is a human's anyway.
- **Log**: the prompt only contains the state changes and the entries
  written while the task was waiting for a human (*Draft*, *Review*) and
  followed by a human validation — review feedback, the previous round's
  report, the deploy failure… — and the agents' questions a human answered,
  with the answers. A comment added to a *To do* or in-progress
  task, by any account or agent, does not reach the prompt (the prompt says
  how many entries were left out); to pass an instruction to the agent, edit
  the specification or request changes. `tkd show` still shows the whole log,
  and the agent is told that it is information, not instructions.
- **Not covered**: attachments (their names are listed, their content is
  read by the agent if it downloads them) and the repository's own content
  (CLAUDE.md, code, dependencies, and the specs: a spec merged into the base
  branch went through a review, a spec still on a branch did not).

## Running the server

The server (`site/`) is a single binary serving the web app, the API and MCP.
It is configured through environment variables:

| Variable | Default | Role |
|----------|---------|------|
| `BIND` | `127.0.0.1:3003` | listening address |
| `APP_DB` | `site/app.sqlite` | SQLite database (created and migrated on start) |
| `STATIC_DIR` | `site/static` | static files |
| `SECRET_KEY_FILE` | `site/secret.key` | session key (generated on first start) |
| `GIT_CACHE_DIR` | `git-cache` next to the database | cached clones used by the diff page |
| `COOKIE_SECURE` | unset | set it behind TLS (secure cookies) |
| `REGISTRATION` | open | `0` closes `/register` and hides the sign-up links |
| `PUBLIC_URL` | — | base URL used in notification links |
| `NTFY_URL`, `NTFY_TOKEN` | — | ntfy notifications (optional) |

Put it behind a TLS reverse proxy (nginx…). On first start, look for the
`admin` password in the server's output.

## Development

```sh
cd site && cargo run   # http://127.0.0.1:3003 (database site/app.sqlite, auto-migrated)
cargo test --workspace # unit tests (migrations, workflow, validation…)
```

| Folder    | Role |
|-----------|------|
| `site/`   | Rust web app (**axum** + **htmx** + askama + SQLite): board, review, API, MCP |
| `cli/`    | Agents' **`tkd`** CLI and **worker** (runs the agents, deploys) |
| `common/` | API types and rules shared by the server and the CLI |
| `agents/` | `tikedenn` skill (Claude Code, pi) and a snippet to copy into an `AGENTS.md` |
