//! `tkd` — CLI Tikedenn pour les agents IA (Claude Code, pi) et leur worker :
//! consulter et prendre les tâches du tableau, rendre compte, soumettre en
//! revue, et `tkd worker` pour faire travailler des agents sur les tâches
//! « todo » puis déployer celles qu'un humain a approuvées.

mod agent_log;
mod client;
mod config;
mod deploy;
mod git;
mod logs;
mod redact;
mod render;
mod taskenv;
mod worker;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use client::Client;
use config::Config;
use serde::Serialize;
use std::io::Read;
use std::path::PathBuf;
use tikedenn_common::api::{ClaimNext, CreateTask, PatchTask, TaskDetail};
use tikedenn_common::{is_base_branch, is_valid_status};

const SKILL: &str = include_str!("../../agents/tikedenn/SKILL.md");

#[derive(Parser)]
#[command(name = "tkd", version, about = "Tikedenn board CLI for AI agents and their worker")]
struct Cli {
    /// Sortie JSON (pour les scripts).
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Save the site URL and API token (created on the site's Agents page).
    /// Without `--token`, the token is asked without being displayed (or read
    /// from stdin when it is not a terminal): `--token` shows it in `ps` and
    /// the shell history.
    Login {
        #[arg(long)]
        url: String,
        #[arg(long)]
        token: Option<String>,
    },
    /// Show the identity of the configured token.
    Whoami,
    /// List projects, with their local clone.
    Projects,
    /// List tasks (by default those of the current repository's project).
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        project: Option<String>,
        /// All projects, even inside a repository.
        #[arg(long)]
        all: bool,
    },
    /// Show a task: spec, acceptance criteria, files, log.
    Show { id: i64 },
    /// Claim the next available task and show it (exit code 2 if none).
    Next {
        /// Accepted projects (names or ids); default: the current repository's project.
        #[arg(long)]
        project: Vec<String>,
        /// Any project.
        #[arg(long)]
        all: bool,
        /// Lease duration in minutes.
        #[arg(long)]
        ttl: Option<i64>,
    },
    /// Claim a task (todo → progress) or renew your lease.
    Claim {
        id: i64,
        #[arg(long)]
        ttl: Option<i64>,
    },
    /// Give a task back (to todo by default).
    Release {
        id: i64,
        #[arg(short, long)]
        message: Option<String>,
        /// Keep the current state (only drop the claim).
        #[arg(long)]
        keep_state: bool,
    },
    /// Move a task (agents: todo↔progress, progress→review, deploy→done/review).
    Move {
        id: i64,
        status: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Push the task branch if needed, then move the task to review with a report.
    Submit {
        id: i64,
        /// Report for the reviewer ("-" reads stdin).
        #[arg(short, long)]
        message: String,
    },
    /// Ask a blocking question on your task (in progress): it goes back to todo and no
    /// agent takes it again until a human answers ("-" reads stdin). Stop working on it.
    Ask {
        id: i64,
        #[arg(short, long)]
        message: String,
    },
    /// Add a note to the task log ("-" reads stdin).
    Comment {
        id: i64,
        #[arg(short, long)]
        message: String,
    },
    /// Set the task's git branch.
    Branch { id: i64, name: String },
    /// Propose a new task (created in draft).
    Create {
        title: String,
        /// Description ("-" reads stdin).
        #[arg(short, long, default_value = "")]
        description: String,
        #[arg(short, long, default_value = "")]
        acceptance: String,
        #[arg(long)]
        project: Option<String>,
        /// 0 low, 1 normal, 2 high, 3 urgent.
        #[arg(long)]
        priority: Option<i64>,
        /// Ids of tasks this one depends on (e.g. --depends-on 12,15).
        #[arg(long, value_delimiter = ',')]
        depends_on: Vec<i64>,
        /// implement (default), specify, plan or breakdown.
        #[arg(long)]
        kind: Option<String>,
        /// Spec folder in the project's repository (e.g. specs/001-export-csv).
        #[arg(long, default_value = "")]
        spec: String,
    },
    /// Update a task: only the given fields change.
    Update {
        id: i64,
        #[arg(long)]
        title: Option<String>,
        /// New description ("-" reads stdin).
        #[arg(short, long)]
        description: Option<String>,
        /// New acceptance criteria ("-" reads stdin).
        #[arg(short, long)]
        acceptance: Option<String>,
        /// Project id or name ("" = no project).
        #[arg(long)]
        project: Option<String>,
        /// 0 low, 1 normal, 2 high, 3 urgent.
        #[arg(long)]
        priority: Option<i64>,
        #[arg(long)]
        branch: Option<String>,
        /// Replaces all dependencies, e.g. --depends-on 12,15 ("" = none).
        #[arg(long)]
        depends_on: Option<String>,
        /// implement, specify, plan or breakdown.
        #[arg(long)]
        kind: Option<String>,
        /// Spec folder in the project's repository ("" = none).
        #[arg(long)]
        spec: Option<String>,
    },
    /// Attach a file to a task.
    Attach { id: i64, file: PathBuf },
    /// Download an attached file.
    Download {
        file_id: i64,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Deploy an approved task now (merge into the base branch, push, publish).
    Deploy {
        id: i64,
        /// Merge locally without pushing nor publishing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run agents on todo tasks (one git worktree per task) and deploy approved tasks.
    Worker {
        /// claude or pi, for projects without an agent of their own (default from the config: claude).
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        max_parallel: Option<usize>,
        #[arg(long)]
        poll: Option<u64>,
        /// Only these projects (names or ids).
        #[arg(long)]
        project: Vec<String>,
        /// Do not deploy approved tasks.
        #[arg(long)]
        no_deploy: bool,
        /// Only deploy (do not run agents).
        #[arg(long)]
        deploy_only: bool,
        /// One round: process what is available, wait for it, exit.
        #[arg(long)]
        once: bool,
    },
    /// Show the worker log of a task's agent (latest run); without id, list recent logs.
    Logs {
        id: Option<i64>,
        /// Keep printing new lines as the agent works.
        #[arg(short, long)]
        follow: bool,
        /// The deploy log instead of the agent log.
        #[arg(long)]
        deploy: bool,
    },
    /// Install the `tikedenn` skill for Claude Code (~/.claude/skills) and pi (~/.pi/agent/skills).
    InstallSkill,
}

fn print_json<T: Serialize>(v: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

fn print_task(json: bool, t: &TaskDetail) -> Result<()> {
    if json {
        print_json(t)
    } else {
        print!("{}", render::task_markdown(t));
        Ok(())
    }
}

/// Message d'une option `-m` : « - » lit l'entrée standard.
fn message(m: &str) -> Result<String> {
    if m == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        Ok(s)
    } else {
        Ok(m.to_string())
    }
}

/// Liste d'ids séparés par des virgules (« 12, #15 ») ; vide = aucun.
fn parse_ids(s: &str) -> Result<Vec<i64>> {
    s.split(',')
        .map(|p| p.trim().trim_start_matches('#'))
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().with_context(|| format!("Invalid task id '{p}'")))
        .collect()
}

/// Projet du dépôt git courant (d'après son remote origin).
fn current_project(client: &Client) -> Option<tikedenn_common::api::Project> {
    let cwd = std::env::current_dir().ok()?;
    let url = git::origin_url(&cwd)?;
    client.projects(Some(&url)).ok()?.into_iter().next()
}

/// Base du projet de la tâche (« main/master » si non configurée) si `branch`
/// la désigne : une tâche ne travaille jamais sur la branche de base.
fn task_base_branch(task: &TaskDetail, branch: &str) -> Option<String> {
    let base = task.repo.as_ref().map(|p| p.default_branch.trim()).unwrap_or("");
    is_base_branch(branch, base).then(|| if base.is_empty() { "main/master".into() } else { format!("`{base}`") })
}

/// Avant une soumission : pousse la branche courante si c'est celle de la
/// tâche et qu'elle a des commits non poussés.
fn push_if_task_branch(task: &TaskDetail) -> Result<()> {
    let Ok(cwd) = std::env::current_dir() else { return Ok(()) };
    let branch = &task.summary.branch;
    if branch.is_empty() || git::current_branch(&cwd).as_deref() != Some(branch.as_str()) {
        return Ok(());
    }
    // Jamais de push direct sur la base, même si la tâche y pointe.
    if let Some(base) = task_base_branch(task, branch) {
        bail!("The task branch `{branch}` is the base branch ({base}): not pushing it. Set a dedicated branch with `tkd branch`.");
    }
    if !git::is_clean(&cwd) {
        eprintln!("warning: uncommitted changes in {} are not part of the submission.", cwd.display());
    }
    let pushed = git::remote_branch_exists(&cwd, branch)
        && git::git(&cwd, &["rev-list", "--count", &format!("origin/{branch}..HEAD")])
            .map(|n| n == "0")
            .unwrap_or(false);
    if !pushed {
        eprintln!("Pushing {branch}…");
        git::git(&cwd, &["push", "-u", "origin", &format!("HEAD:refs/heads/{branch}")])?;
    }
    Ok(())
}

fn install_skill() -> Result<()> {
    let home = config::home();
    for dir in [home.join(".claude/skills/tikedenn"), home.join(".pi/agent/skills/tikedenn")] {
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("SKILL.md");
        std::fs::write(&path, SKILL)?;
        println!("Installed {}", path.display());
    }
    Ok(())
}

/// Lit le token de `tkd login` : invite sans écho sur un terminal, sinon
/// première ligne de stdin (`tkd login --url … < fichier`, pipe).
fn read_token() -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.is_terminal() {
        eprint!("API token (not displayed): ");
        std::io::stderr().flush()?;
        let _echo = EchoOff::new();
        stdin.lock().read_line(&mut line)?; // ECHONL : le retour à la ligne reste affiché
    } else {
        stdin.lock().read_line(&mut line)?;
    }
    Ok(line.trim().to_string())
}

/// Désactive l'écho du terminal (stdin) tant qu'il vit ; restaure l'état
/// initial à la destruction. Sans effet hors Unix ou si stdin n'est pas un tty.
struct EchoOff {
    #[cfg(unix)]
    saved: Option<libc::termios>,
}

impl EchoOff {
    fn new() -> Self {
        #[cfg(unix)]
        {
            // SAFETY: termios est une structure C simple, remplie par tcgetattr
            // avant toute lecture ; seul le descripteur 0 (stdin) est utilisé.
            unsafe {
                let mut t: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
                    return Self { saved: None };
                }
                let saved = t;
                t.c_lflag &= !libc::ECHO;
                t.c_lflag |= libc::ECHONL;
                if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) != 0 {
                    return Self { saved: None };
                }
                Self { saved: Some(saved) }
            }
        }
        #[cfg(not(unix))]
        Self {}
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(t) = self.saved {
            // SAFETY: restaure l'état lu par tcgetattr sur le même descripteur.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t);
            }
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let json = cli.json;
    let cfg = Config::load()?;
    match cli.cmd {
        Cmd::Login { url, token } => {
            let mut cfg = cfg;
            cfg.url = url.trim_end_matches('/').to_string();
            let token = match token {
                Some(t) => t,
                None => read_token()?,
            };
            cfg.token = token.trim().to_string();
            if cfg.token.is_empty() {
                bail!("No token given.");
            }
            let me = Client::new(&cfg)?.me().context("The site refused this token")?;
            let path = cfg.save()?;
            println!("Logged in as {} ({}) — saved to {}", me.claimer(), me.scope, path.display());
        }
        Cmd::InstallSkill => install_skill()?,
        Cmd::Logs { id, follow, deploy } => logs::run(&cfg, id, follow, deploy)?,
        cmd => {
            let client = Client::new(&cfg)?;
            run_api(cmd, &cfg, &client, json)?;
        }
    }
    Ok(())
}

fn run_api(cmd: Cmd, cfg: &Config, client: &Client, json: bool) -> Result<()> {
    match cmd {
        Cmd::Whoami => {
            let me = client.me()?;
            if json {
                print_json(&me)?;
            } else {
                println!("{} ({}) on {}", me.claimer(), me.scope, cfg.url);
            }
        }
        Cmd::Projects => list_projects(cfg, client, json)?,
        Cmd::List { status, project, all } => list_tasks(client, json, status, project, all)?,
        Cmd::Show { id } => print_task(json, &client.task(id)?)?,
        Cmd::Next { project, all, ttl } => next_task(client, json, project, all, ttl)?,
        Cmd::Claim { id, ttl } => print_task(json, &client.claim(id, ttl, None)?)?,
        Cmd::Release { id, message: m, keep_state } => {
            let note = m.as_deref().map(message).transpose()?;
            let status = if keep_state { None } else { Some("todo") };
            let t = client.release(id, status, note.as_deref())?;
            println!("Task #{id} released ({}).", t.summary.status);
        }
        Cmd::Move { id, status, message: m } => {
            if !is_valid_status(&status) {
                bail!("Unknown status '{status}'.");
            }
            let note = m.as_deref().map(message).transpose()?;
            let t = client.move_to(id, &status, note.as_deref())?;
            println!("Task #{id} is now {}.", t.summary.status);
        }
        Cmd::Submit { id, message: m } => {
            let report = message(&m)?;
            if report.trim().is_empty() {
                bail!("The report is empty.");
            }
            push_if_task_branch(&client.task(id)?)?;
            client.move_to(id, "review", Some(&report))?;
            println!("Task #{id} submitted for review.");
        }
        Cmd::Comment { id, message: m } => {
            client.comment(id, &message(&m)?, "comment")?;
            println!("Comment added to #{id}.");
        }
        Cmd::Ask { id, message: m } => {
            let question = message(&m)?;
            if question.trim().is_empty() {
                bail!("The question is empty.");
            }
            client.ask(id, &question)?;
            println!("Question asked on #{id}: the task is back in todo until a human answers. Stop working on it now.");
        }
        Cmd::Branch { id, name } => {
            // Le serveur refuse aussi ; vérifié ici pour un message clair.
            if let Some(base) = task_base_branch(&client.task(id)?, &name) {
                bail!("`{}` is the base branch of the project ({base}): a task needs its own branch.", name.trim());
            }
            let t = client.set_branch(id, &name)?;
            println!("Task #{id} branch: {}", t.summary.branch);
        }
        cmd => run_edit(cmd, cfg, client, json)?,
    }
    Ok(())
}

/// Commandes de `run_api` qui créent ou modifient des tâches, échangent des
/// fichiers ou lancent le worker.
fn run_edit(cmd: Cmd, cfg: &Config, client: &Client, json: bool) -> Result<()> {
    match cmd {
        Cmd::Create { title, description, acceptance, project, priority, depends_on, kind, spec } => {
            let project = project.or_else(|| current_project(client).map(|p| p.name));
            let c = CreateTask {
                title,
                description: message(&description)?,
                acceptance,
                project,
                priority,
                branch: String::new(),
                depends_on,
                kind,
                spec_ref: spec,
            };
            let t = client.create(&c)?;
            if json {
                print_json(&t)?;
            } else {
                println!("Created #{} in draft.", t.summary.id);
            }
        }
        Cmd::Update { id, title, description, acceptance, project, priority, branch, depends_on, kind, spec } => {
            let p = PatchTask {
                title,
                description: description.as_deref().map(message).transpose()?,
                acceptance: acceptance.as_deref().map(message).transpose()?,
                project,
                priority,
                branch,
                depends_on: depends_on.as_deref().map(parse_ids).transpose()?,
                kind,
                spec_ref: spec,
            };
            let t = client.update(id, &p)?;
            if json {
                print_json(&t)?;
            } else {
                println!("Task #{id} updated.");
            }
        }
        Cmd::Attach { id, file } => {
            let data = std::fs::read(&file).with_context(|| format!("Could not read {}", file.display()))?;
            let name = file.file_name().context("Invalid file name")?.to_string_lossy().into_owned();
            client.attach(id, &name, "application/octet-stream", &data)?;
            println!("Attached {name} to #{id}.");
        }
        Cmd::Download { file_id, output } => download(client, file_id, output)?,
        Cmd::Deploy { id, dry_run } => deploy_task(cfg, client, id, dry_run)?,
        Cmd::Worker { agent, max_parallel, poll, project, no_deploy, deploy_only, once } => {
            let opts = worker::WorkerOpts {
                agent: agent.unwrap_or_else(|| cfg.worker.agent.clone()),
                max_parallel: max_parallel.unwrap_or(cfg.worker.max_parallel).max(1),
                poll_seconds: poll.unwrap_or(cfg.worker.poll_seconds),
                projects: project,
                work: !deploy_only,
                deploy: !no_deploy,
                once,
            };
            worker::run(cfg.clone(), opts)?;
        }
        _ => unreachable!(),
    }
    Ok(())
}

/// Fichier joint `file_id`, écrit dans `output` ou sur la sortie standard.
fn download(client: &Client, file_id: i64, output: Option<PathBuf>) -> Result<()> {
    let data = client.download(file_id)?;
    match output {
        Some(path) => {
            std::fs::write(&path, data)?;
            println!("Saved {}", path.display());
        }
        None => {
            use std::io::Write;
            std::io::stdout().write_all(&data)?;
        }
    }
    Ok(())
}

/// `tkd deploy` : déploie à la main une tâche approuvée.
fn deploy_task(cfg: &Config, client: &Client, id: i64, dry_run: bool) -> Result<()> {
    let me = client.me()?;
    let task = client.task(id)?;
    if task.summary.status != "deploy" {
        bail!("Task #{id} is in {}: only approved tasks (deploy) can be deployed.", task.summary.status);
    }
    let project = task.repo.clone().context("The task has no project.")?;
    let repo = git::find_local_repo(cfg, &project)
        .with_context(|| format!("No local clone of project {}.", project.name))?;
    let task = client.claim(id, Some(120), Some("deploy"))?;
    let ctx = worker::Ctx::new(cfg.clone(), client.clone(), me.claimer());
    deploy::deploy_and_report(&ctx, task, &project, &repo, dry_run, &cfg.worker.agent);
    Ok(())
}

fn list_projects(cfg: &Config, client: &Client, json: bool) -> Result<()> {
    let projects = client.projects(None)?;
    if json {
        return print_json(&projects);
    }
    for p in projects {
        let local = git::find_local_repo(cfg, &p)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "no local clone".into());
        let publish = if p.publish_name.is_empty() { "-".into() } else { format!("publish {}", p.publish_name) };
        let agent = match p.agent.as_str() {
            "" => "default agent",
            "none" => "humans only",
            a => a,
        };
        println!("{:<4} {:<20} {}  [{local}] [{publish}] [{agent}]", p.id, p.name, p.git_repo);
    }
    Ok(())
}

fn list_tasks(client: &Client, json: bool, status: Option<String>, project: Option<String>, all: bool) -> Result<()> {
    let project = match (project, all) {
        (Some(p), _) => Some(p),
        (None, false) => current_project(client).map(|p| p.name),
        (None, true) => None,
    };
    let tasks = client.tasks(status.as_deref(), project.as_deref())?;
    if json {
        return print_json(&tasks);
    }
    if tasks.is_empty() {
        println!("No task.");
    }
    for t in &tasks {
        println!("{}", render::task_line(t));
    }
    Ok(())
}

/// `tkd next` : prend la prochaine tâche ; code de sortie 2 s'il n'y en a pas.
fn next_task(client: &Client, json: bool, project: Vec<String>, all: bool, ttl: Option<i64>) -> Result<()> {
    let projects = if !project.is_empty() || all {
        project
    } else {
        current_project(client).map(|p| vec![p.name]).unwrap_or_default()
    };
    let req = ClaimNext { projects, status: Some("todo".into()), ttl_minutes: ttl };
    match client.claim_next(&req)? {
        client::Next::Task(t) => print_task(json, &t)?,
        none => {
            if json {
                println!("null");
            } else if matches!(none, client::Next::Suspended) {
                eprintln!("No task: agents are suspended from the board (they finish their current tasks but take no new ones).");
            } else {
                eprintln!("No task available.");
            }
            std::process::exit(2);
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("tkd: {e:#}");
        std::process::exit(1);
    }
}
