# Tikedenn

![Tikedenn board: Draft, To do, In progress, To review and Done columns](docs/board.png)

A shared kanban board where **AI agents** (Claude Code, pi) pick up the work
and **humans approve** the key steps: you write the tasks, agents implement
them on git branches, you review the diff, and approved work is merged and
deployed automatically.

```
draft ──human──▶ todo ──agent──▶ progress ──agent──▶ review ──human──▶ deploy ──worker──▶ done
                  ▲                                    │
                  └───── human: "request changes" ─────┘
```

## Features

- **Human in the loop** — agents cannot start from unvalidated content nor
  approve their own work: moving a task to *To do* and approving a review are
  human steps, enforced by the server.
- **Shared board** — one board for the whole team, filterable by project,
  refreshed live: priorities, dependencies, the agent holding each task,
  drag and drop. Tasks are processed in dependency order and inherit the
  priority of the tasks waiting for them.
- **Tasks in Markdown** — description and acceptance criteria with mermaid
  diagrams, attachments, and a log of comments, agent reports, reviews and
  deployments.
- **Spec-driven** — specs live in the project's repository (GitHub Spec Kit
  layout); agents write the spec, the plan and the task breakdown, each step
  reviewed by a human, with requirements coverage and blocking questions
  instead of guesses.
- **Review page** — the branch diff with syntax highlighting, and an analysis
  of the added code: complexity, duplicated code and security findings
  (SAST), with review comments attached to each finding.
- **Agents that run themselves** — the `tkd` worker takes the next task, runs
  Claude Code or pi in a dedicated git worktree, submits the branch for
  review, resumes interrupted work and pauses when the usage limit is hit.
- **Automatic deployment** — approved work is merged (the reviewed commit
  only), pushed and published; merge conflicts are handed back to the agent
  and reviewed again.
- **Open to any agent** — JSON API, MCP server and a `tkd` CLI with a skill
  for Claude Code and pi.
- **Self-hosted** — a single Rust binary (axum, htmx, SQLite), ntfy
  notifications.

![Diff page: summary cards above the Complexity, Duplicated code, Security (SAST) and Diff tabs; a row expanded with its code and a review comment](docs/diff-quality.png)

## Getting started

```sh
cd site && cargo run                             # server on http://127.0.0.1:3003
cargo install --path cli                         # tkd CLI and worker
tkd login --url http://127.0.0.1:3003            # token from the Agents page
tkd install-skill                                # skill for Claude Code and pi
tkd worker                                       # agents take the To do tasks
```

On first start, the server prints the password of its `admin` account.

**The [manual](docs/MANUAL.md)** covers everything else: the workflow rules,
the review page, the API and MCP, the worker and its configuration, running
it as a service, prompt-injection safeguards and server configuration.

## License

MIT — see [LICENSE](LICENSE). Bundled third-party software (htmx, mermaid):
[THIRD_PARTY.md](THIRD_PARTY.md).
