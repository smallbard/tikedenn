//! Déploiement d'une tâche approuvée (état « deploy ») : merge de sa
//! branche dans la branche de base (dans un worktree dédié), push, puis
//! `publish <nom>` (depuis ce worktree) si le projet a un nom de publication.
//! Succès → « done » avec le log de publication ; échec → retour en « review »
//! avec l'erreur (après le push : « merged and pushed, publish failed »).
//! En cas de conflit de merge, l'agent du projet tente d'abord de rebaser la
//! branche sur la base ; la tâche revient en revue dans tous les cas (la
//! résolution des conflits doit être relue avant le déploiement).
//! Seul le commit approuvé (`approved_sha`) est mergé : si la branche a
//! bougé depuis l'approbation, la tâche revient en revue sans rien merger.

use crate::git::{self, base_branch, git, git_ok, remote_branch_exists};
use crate::redact;
use crate::render::prompt_markdown;
use crate::worker::{
    agent_log_hint, deploy_worktree, hygiene_rules, log_file, prepare_worktree, project_agent, run_agent, task_worktree, Ctx, Outcome,
    RunningMarker,
};
use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::{Command, Stdio};
use tikedenn_common::api::{Project, TaskDetail};
use tikedenn_common::NO_AGENT;

/// La branche de la tâche ne se merge plus proprement dans la base.
#[derive(Debug)]
pub struct MergeConflict {
    pub branch: String,
    pub base: String,
    pub detail: String,
}

impl std::fmt::Display for MergeConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Merge conflict between `{}` and `{}`: the branch must be rebased on {}.\n{}",
            self.branch, self.base, self.base, self.detail
        )
    }
}

impl std::error::Error for MergeConflict {}

/// Le merge est poussé sur la base mais la publication a échoué : ce n'est
/// pas un échec du déploiement du code, seulement de sa publication.
#[derive(Debug)]
pub struct PublishFailed {
    /// Résumé du merge déjà poussé.
    pub merged: String,
    pub detail: String,
}

impl std::fmt::Display for PublishFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} Publish failed: {}", self.merged, self.detail)
    }
}

impl std::error::Error for PublishFailed {}

/// Vérifie que la branche distante pointe toujours sur le commit approuvé
/// par la revue (`approved`) et renvoie ce commit, seul à merger.
fn check_approved<'a>(branch: &str, approved: &'a str, remote_head: &str) -> Result<&'a str> {
    let approved = approved.trim();
    if approved.is_empty() {
        bail!(
            "No approved commit is recorded for `{branch}` (approved before this check existed, or the branch \
             changed since): review the diff and approve the task again."
        );
    }
    let remote_head = remote_head.trim();
    if !remote_head.eq_ignore_ascii_case(approved) {
        bail!(
            "Branch `{branch}` moved after the approval: approved commit `{approved}`, the branch is now at \
             `{remote_head}`. Commits pushed after the approval were not reviewed, so nothing was merged: review \
             the diff again and approve the task to deploy it."
        );
    }
    Ok(approved)
}

/// Résultat d'un déploiement réussi.
struct Deployed {
    summary: String,
}

/// Merge la branche de la tâche dans la base, dans le worktree détaché `wt`
/// (le clone de l'utilisateur n'est pas touché), et pousse. Renvoie le
/// commit poussé (`wt` y est).
fn merge_and_push(task: &TaskDetail, repo: &Path, wt: &Path, base: &str, dry_run: bool) -> Result<String> {
    let id = task.summary.id;
    let branch = task.summary.branch.trim();
    // Deux essais : si la base a avancé entre le fetch et le push, on refait le merge.
    for attempt in 0..2 {
        git::fetch(repo)?;
        git::remove_worktree(repo, wt);
        std::fs::create_dir_all(wt.parent().unwrap_or(repo))?;
        git(repo, &["worktree", "add", "--detach", &wt.to_string_lossy(), &format!("origin/{base}")])?;
        if !branch.is_empty() {
            if !remote_branch_exists(repo, branch) {
                bail!("Branch `{branch}` is not on the remote: nothing was pushed, so there is nothing to deploy. Move the task back to To do.");
            }
            // Seul le commit approuvé est déployé : un push sur la branche
            // après l'approbation n'a pas été relu.
            let remote_head = git(repo, &["rev-parse", "--verify", &format!("refs/remotes/origin/{branch}^{{commit}}")])?;
            let approved = check_approved(branch, &task.approved_sha, &remote_head)?;
            let message = format!("Merge task #{id}: {}\n\nBranch: {branch} ({approved})", task.summary.title);
            if let Err(e) = git(wt, &["merge", "--no-ff", "-m", &message, approved]) {
                let files = git(wt, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
                let _ = git(wt, &["merge", "--abort"]);
                let detail = if files.trim().is_empty() {
                    format!("{e:#}")
                } else {
                    format!("Conflicting files: {}", files.split_whitespace().collect::<Vec<_>>().join(", "))
                };
                return Err(MergeConflict { branch: branch.into(), base: base.into(), detail }.into());
            }
        }
        let head = git(wt, &["rev-parse", "--short", "HEAD"])?;
        if dry_run {
            return Ok(head);
        }
        match git(wt, &["push", "origin", &format!("HEAD:refs/heads/{base}")]) {
            Ok(_) => return Ok(head),
            Err(e) if attempt == 0 => eprintln!("[#{id}] push rejected, retrying: {e}"),
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Indication pour lire un journal localement : il n'est jamais recopié sur le
/// tableau (la sortie de `publish` décrit l'hôte de publication).
fn deploy_log_hint(id: i64) -> String {
    format!("full output: `tkd logs {id} --deploy` on the worker's machine")
}

/// Lance `publish <nom> --repo <dir>`. Sa sortie reste dans le journal local.
fn publish(ctx: &Ctx, id: i64, name: &str, dir: &Path) -> Result<()> {
    let cmd = &ctx.cfg.worker.publish_command;
    if cmd.is_empty() {
        bail!("No publish command configured.");
    }
    // Validé par le site ; revérifié ici (défense en profondeur) : un nom
    // commençant par `-` serait pris pour une option. Pas de `--` : `publish`
    // lit le projet en premier argument et ne l'accepte pas.
    if !tikedenn_common::is_valid_publish_name(name) {
        bail!("Invalid publish name `{name}` (letters, digits, '-', '_' or '.', not starting with '-').");
    }
    let (log_path, log) = log_file(&ctx.cfg, &format!("deploy-{id}"))?;
    println!("[#{id}] publishing with `{} {name}` (log {})", cmd.join(" "), log_path.display());
    let status = Command::new(&cmd[0])
        .args(&cmd[1..])
        .arg(name)
        .arg("--repo")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .status()
        .with_context(|| format!("Could not run {}", cmd[0]))?;
    if !status.success() {
        bail!("`{} {name}` failed ({status}); {}.", cmd.join(" "), deploy_log_hint(id));
    }
    Ok(())
}

fn deploy(ctx: &Ctx, task: &TaskDetail, project: &Project, repo: &Path, dry_run: bool) -> Result<Deployed> {
    let id = task.summary.id;
    let base = base_branch(repo, project)?;
    // Avant toute opération git : l'erreur renvoie la tâche en revue.
    let branch = task.summary.branch.trim();
    if !branch.is_empty() {
        git::ensure_not_base(branch, &base, project)?;
    }
    // Le ménage des worktrees (`gc_worktrees`) laisse celui-ci tranquille.
    let _marker = RunningMarker::create(&ctx.cfg, id);
    let wt = deploy_worktree(&ctx.cfg, project, id);
    let result = merge_push_publish(ctx, task, project, repo, &wt, &base, dry_run);
    // Succès ou échec (conflit, push refusé, publication ratée) : le worktree
    // de déploiement ne sert plus.
    git::remove_worktree(repo, &wt);
    let summary = result?;
    if !dry_run {
        // Tâche terminée : son worktree de travail et sa branche locale ne servent plus.
        let task_wt = task_worktree(&ctx.cfg, project, id);
        if task_wt.exists() {
            git::remove_worktree(repo, &task_wt);
        }
        if !branch.is_empty() {
            let _ = git(repo, &["branch", "-D", branch]);
        }
    }
    Ok(Deployed { summary })
}

/// Merge et push dans le worktree de déploiement `wt`, puis publication.
/// Renvoie le résumé du déploiement.
fn merge_push_publish(
    ctx: &Ctx,
    task: &TaskDetail,
    project: &Project,
    repo: &Path,
    wt: &Path,
    base: &str,
    dry_run: bool,
) -> Result<String> {
    let id = task.summary.id;
    let branch = task.summary.branch.trim();
    let head = merge_and_push(task, repo, wt, base, dry_run)?;
    let mut summary = if branch.is_empty() {
        format!("No branch to merge; `{base}` is at {head}.")
    } else if dry_run {
        format!("Dry run: `{branch}` merges cleanly into `{base}` ({head}, not pushed).")
    } else {
        format!("Merged `{branch}` into `{base}` ({head}) and pushed.")
    };
    let name = project.publish_name.trim();
    // Une tâche specify / plan ne change que des documents de spec : rien à publier.
    if tikedenn_common::kind_is_docs_only(&task.summary.kind) && !name.is_empty() {
        summary.push_str(&format!(" Not published: a {} task only changes spec documents.", task.summary.kind));
        return Ok(summary);
    }
    if !name.is_empty() && !dry_run {
        // Publication depuis le worktree de déploiement, au commit poussé : le
        // clone de l'utilisateur n'est jamais touché (il peut porter des
        // commits non poussés ou diverger de la base).
        publish(ctx, id, name, wt).map_err(|e| PublishFailed { merged: summary.clone(), detail: format!("{e:#}") })?;
        summary.push_str(&format!(" Published with `publish {name}` ({}).", deploy_log_hint(id)));
    } else if !name.is_empty() {
        summary.push_str(&format!(" Would publish with `publish {name}`."));
    }
    Ok(summary)
}

/// Consigne donnée à l'agent pour rebaser la branche d'une tâche approuvée.
fn rebase_prompt(task: &TaskDetail, c: &MergeConflict, wt: &Path) -> String {
    let (id, branch, base) = (task.summary.id, &c.branch, &c.base);
    format!(
        r#"You are an autonomous coding agent. Task #{id} of the Tikedenn board was approved by a human, but its branch
`{branch}` no longer merges into `{base}` (other work landed on `{base}` since). Your working directory is a dedicated
git worktree on `{branch}`, at the approved commit.

<task>
{card}
</task>

<merge-error>
{detail}
</merge-error>

Your only job is to rebase `{branch}` on `{base}`:
1. `git fetch origin && git rebase origin/{base}`. Resolve each conflict keeping the intent of both sides: the task's
   change and what landed on `{base}`. Do not add unrelated changes.
2. Build and run the relevant tests (following the repository's CLAUDE.md / AGENTS.md).
3. Push the rebased branch: `git push --force-with-lease origin {branch}`. Never push to `{base}`.
4. Do not change the task's status (no `tkd submit`, `tkd release`): the worker checks the result and sends the task
   back to human review, who will read your resolution.
If you cannot resolve the conflicts safely, run `git rebase --abort` and explain why.
End with a short report: the conflicting files, how you resolved each one, and the tests you ran.

{hygiene}"#,
        hygiene = hygiene_rules(wt),
        card = prompt_markdown(task),
        detail = c.detail.trim(),
    )
}

/// Vrai si une opération git (rebase, merge) est restée en cours dans `wt`.
fn operation_in_progress(wt: &Path) -> bool {
    ["rebase-merge", "rebase-apply", "MERGE_HEAD"].iter().any(|p| {
        git(wt, &["rev-parse", "--git-path", p]).map(|path| wt.join(path).exists()).unwrap_or(false)
    })
}

/// Fait rebaser la branche par l'agent du projet. Renvoie le compte rendu à
/// joindre au retour en revue si la branche poussée contient désormais la
/// base, une erreur sinon.
fn rebase_with_agent(ctx: &Ctx, agent: &str, task: &TaskDetail, project: &Project, repo: &Path, c: &MergeConflict) -> Result<String> {
    let id = task.summary.id;
    let (branch, base) = (c.branch.as_str(), c.base.as_str());
    // Build et tests de l'agent dans le worktree de la tâche : `gc_worktrees`
    // ne doit pas en vider le cache (ce marqueur protège des autres workers
    // de la machine ; celui-ci compte le déploiement en cours dans `running`).
    let _marker = RunningMarker::create(&ctx.cfg, id);
    let wt = task_worktree(&ctx.cfg, project, id);
    prepare_worktree(repo, &wt, branch, base)?;
    // On repart exactement de la branche approuvée (les restes locaux de la
    // phase de travail ont été poussés ou relus avant l'approbation).
    let _ = git(&wt, &["rebase", "--abort"]);
    let _ = git(&wt, &["merge", "--abort"]);
    git(&wt, &["checkout", "-B", branch, &format!("origin/{branch}")])?;
    git(&wt, &["reset", "--hard", &format!("origin/{branch}")])?;

    println!("[#{id}] merge conflict: asking {agent} to rebase `{branch}` on `{base}`");
    let announce = format!("Merge conflict with `{base}`: the worker asked {agent} to rebase `{branch}`");
    let (outcome, log_path, _limit) = run_agent(ctx, agent, id, &wt, &rebase_prompt(task, c, &wt), "deploy", &announce)?;
    let tail = redact::log_excerpt(&log_path, 30, 3000);
    let what = match &outcome {
        Outcome::Lost(reason) => bail!("the task was taken over ({reason})."),
        Outcome::Stopped(reason) => bail!("the agent was stopped: {reason}."),
        Outcome::TimedOut => format!("was stopped after {} minutes", ctx.cfg.worker.agent_timeout_minutes),
        Outcome::Exited(s) => format!("exited ({s})"),
    };
    if operation_in_progress(&wt) {
        let _ = git(&wt, &["rebase", "--abort"]);
        let _ = git(&wt, &["merge", "--abort"]);
        bail!("{agent} {what} with the rebase unfinished.\n\nLast output (secrets masked; {}):\n```\n{tail}\n```", agent_log_hint(id));
    }
    git::fetch(&wt)?;
    let has_base = |rev: &str| git_ok(&wt, &["merge-base", "--is-ancestor", &format!("origin/{base}"), rev]);
    let remote = format!("origin/{branch}");
    // Rebasée localement mais pas poussée : le worker pousse.
    if !has_base(&remote) && has_base("HEAD") && git::is_clean(&wt) {
        git(&wt, &["push", "--force-with-lease", "origin", &format!("HEAD:refs/heads/{branch}")])?;
        git::fetch(&wt)?;
    }
    if !has_base(&remote) {
        bail!("{agent} {what} without rebasing `{branch}` on `{base}`.\n\nLast output (secrets masked; {}):\n```\n{tail}\n```", agent_log_hint(id));
    }
    let head = git(&wt, &["rev-parse", "--short", &remote])?;
    Ok(format!(
        "{agent} rebased `{branch}` on `{base}` and pushed it ({head}). Review the conflict resolution in the diff, \
         then approve again to deploy.\n\nAgent report (end of its log, secrets masked; {}):\n```\n{tail}\n```",
        agent_log_hint(id)
    ))
}

/// Déploie une tâche prise en charge (état deploy) et rend compte sur le
/// tableau : done si tout a réussi, review avec l'erreur sinon. En
/// `dry_run`, rien n'est poussé ni publié et la tâche reste en deploy. En
/// cas de conflit de merge, `default_agent` (ou l'agent du projet) tente un
/// rebase avant le retour en revue.
pub fn deploy_and_report(ctx: &Ctx, task: TaskDetail, project: &Project, repo: &Path, dry_run: bool, default_agent: &str) {
    let id = task.summary.id;
    println!("[#{id}] deploying {} ({})", task.summary.title, project.name);
    let result = deploy(ctx, &task, project, repo, dry_run);
    let report = match result {
        Ok(d) => {
            println!("[#{id}] {}", d.summary);
            if dry_run {
                ctx.client.release(id, None, Some(&d.summary)).map(|_| ())
            } else {
                ctx.client.move_to(id, "done", Some(&d.summary)).map(|_| ())
            }
        }
        Err(e) => {
            eprintln!("[#{id}] deploy failed: {e:#}");
            // Après le push, l'échec ne concerne que la publication : le dire
            // sans annoncer un déploiement raté.
            let mut note = if e.is::<PublishFailed>() { format!("{e:#}") } else { format!("Deploy failed: {e:#}") };
            if let Some(conflict) = e.downcast_ref::<MergeConflict>().filter(|_| !dry_run && project.agent != NO_AGENT) {
                let agent = project_agent(project, default_agent);
                match rebase_with_agent(ctx, agent, &task, project, repo, conflict) {
                    Ok(report) => {
                        println!("[#{id}] rebased by {agent}; back to review");
                        note.push_str(&format!("\n\n{report}"));
                    }
                    Err(e) => {
                        eprintln!("[#{id}] rebase by {agent} failed: {e:#}");
                        note.push_str(&format!("\n\nAutomatic rebase failed: {e:#}"));
                    }
                }
            }
            if dry_run {
                ctx.client.release(id, None, Some(&note)).map(|_| ())
            } else {
                ctx.client.move_to(id, "review", Some(&note)).map(|_| ())
            }
        }
    };
    if let Err(e) = report {
        eprintln!("[#{id}] could not update the board: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::{check_approved, deploy, deploy_and_report, PublishFailed};
    use tikedenn_common::NO_AGENT;
    use crate::client::Client;
    use crate::config::Config;
    use crate::git::git;
    use crate::worker::{deploy_worktree, Ctx};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use tikedenn_common::api::{Project, TaskDetail};

    fn test_config() -> Config {
        Config { url: "http://127.0.0.1:9".into(), token: "t".into(), ..Config::default() }
    }

    fn ctx(cfg: &Config) -> Ctx {
        Ctx::new(cfg.clone(), Client::new(cfg).unwrap(), "u/a".into())
    }

    fn project(id: i64, base: &str, publish_name: &str) -> Project {
        Project {
            id,
            name: "p".into(),
            git_repo: String::new(),
            default_branch: base.into(),
            publish_name: publish_name.into(),
            agent: String::new(),
            spec_dir: String::new(),
        }
    }

    /// A task in `deploy` on `branch`, approved at `sha`.
    fn task(id: i64, project_id: i64, branch: &str, sha: &str) -> TaskDetail {
        serde_json::from_value(serde_json::json!({
            "id": id, "title": "t", "status": "deploy", "priority": 0, "project_id": project_id, "project": "p",
            "branch": branch, "claimed_by": null, "claimed_until": null, "claim_active": false,
            "blocked_by": [], "updated_at": "", "description": "", "acceptance": "", "created_by": null,
            "created_at": "", "depends_on": [], "repo": null, "files": [], "log": [], "approved_sha": sha,
        }))
        .unwrap()
    }

    #[test]
    fn a_task_on_the_base_branch_is_never_deployed() {
        let cfg = test_config();
        let project = project(1, "develop", "");
        // Refusé avant toute opération git (le dépôt n'existe même pas).
        let missing = std::env::temp_dir().join("tkd-no-such-repo");
        let e = deploy(&ctx(&cfg), &task(5, 1, "develop", ""), &project, &missing, false).err().unwrap().to_string();
        assert!(e.contains("base branch"), "{e}");
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn only_the_approved_commit_is_deployed() {
        assert_eq!(check_approved("b", SHA, &format!("{SHA}\n")).unwrap(), SHA);
        // Push après l'approbation : refusé, message explicite.
        let other = "1123456789abcdef0123456789abcdef01234567";
        let e = check_approved("b", SHA, other).unwrap_err().to_string();
        assert!(e.contains("moved after the approval") && e.contains(SHA) && e.contains(other), "{e}");
        // Aucun commit figé (approbation ancienne, branche changée) : refusé.
        let e = check_approved("b", "", SHA).unwrap_err().to_string();
        assert!(e.contains("No approved commit"), "{e}");
    }

    fn run(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// Scratch folder `<tmp>/<name>-<pid>` holding a bare `origin.git` and the
    /// user's `clone`, checked out on `main`, with `feat` pushed one commit ahead.
    /// Returns the folder, the clone and the `feat` commit.
    fn origin_and_clone(name: &str) -> (PathBuf, PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (origin, repo) = (dir.join("origin.git"), dir.join("clone"));
        run(&dir, &["init", "--bare", "-q", &origin.to_string_lossy()]);
        run(&dir, &["clone", "-q", &origin.to_string_lossy(), &repo.to_string_lossy()]);
        run(&repo, &["checkout", "-q", "-B", "main"]);
        run(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        run(&repo, &["push", "-q", "origin", "main"]);
        run(&repo, &["checkout", "-q", "-b", "feat"]);
        run(&repo, &["commit", "-q", "--allow-empty", "-m", "work"]);
        run(&repo, &["push", "-q", "origin", "feat"]);
        run(&repo, &["checkout", "-q", "main"]);
        let feat = git(&repo, &["rev-parse", "feat"]).unwrap();
        (dir, repo, feat)
    }

    #[test]
    fn the_deploy_worktree_is_removed_whether_the_deploy_succeeds_or_fails() {
        let (dir, repo, approved) = origin_and_clone("tkd-deploy-wt");
        let mut cfg = test_config();
        cfg.worker.work_dir = dir.join("work").to_string_lossy().into_owned();
        let ctx = ctx(&cfg);
        let project = project(3, "main", "");
        let wt = deploy_worktree(&cfg, &project, 9);
        let worktrees = || git(&repo, &["worktree", "list", "--porcelain"]).unwrap().matches("worktree ").count();
        // Leftover of an interrupted deploy: replaced, then removed.
        std::fs::create_dir_all(wt.join("junk")).unwrap();

        // Failure after the worktree was created (the branch moved after the approval).
        let e = deploy(&ctx, &task(9, 3, "feat", SHA), &project, &repo, true).err().unwrap();
        assert!(e.to_string().contains("moved after the approval"), "{e:#}");
        assert!(!wt.exists(), "deploy worktree left after a failure");
        assert_eq!(worktrees(), 1);

        // Success (dry run: merge without push).
        let d = deploy(&ctx, &task(9, 3, "feat", &approved), &project, &repo, true).unwrap();
        assert!(d.summary.contains("merges cleanly"), "{}", d.summary);
        assert!(!wt.exists(), "deploy worktree left after a success");
        assert_eq!(worktrees(), 1);
        // The running marker is gone with the deploy.
        assert!(!cfg.work_dir().join("running").join("task-9").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn publish_refuses_a_name_that_looks_like_an_option() {
        let dir = std::env::temp_dir().join(format!("tkd-publish-dash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ran = dir.join("ran");
        let mut cfg = test_config();
        cfg.worker.work_dir = dir.join("work").to_string_lossy().into_owned();
        cfg.worker.publish_command =
            vec!["sh".into(), "-c".into(), format!("touch '{}'", ran.display()), "sh".into()];
        let e = super::publish(&ctx(&cfg), 1, "--list", &dir).unwrap_err();
        assert!(format!("{e:#}").contains("Invalid publish name"), "{e:#}");
        assert!(!ran.exists(), "the publish command must not run");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn publishing_uses_the_deploy_worktree_and_a_failure_after_the_push_says_so() {
        let (dir, repo, approved) = origin_and_clone("tkd-deploy-publish");
        // The user's clone: on the base, clean, but with an unpushed commit
        // (diverges from the merge: `--ff-only` would fail).
        run(&repo, &["commit", "-q", "--allow-empty", "-m", "local"]);
        let local = git(&repo, &["rev-parse", "HEAD"]).unwrap();

        let out = dir.join("publish-dir");
        let mut cfg = test_config();
        cfg.worker.work_dir = dir.join("work").to_string_lossy().into_owned();
        // Records the `--repo` folder and its HEAD, then fails.
        let script = format!(
            "printf '%s %s' \"$3\" \"$(git -C \"$3\" rev-parse HEAD)\" > '{}'; exit 3",
            out.display()
        );
        cfg.worker.publish_command = vec!["sh".into(), "-c".into(), script, "sh".into()];
        let project = project(4, "main", "site");

        let e = deploy(&ctx(&cfg), &task(11, 4, "feat", &approved), &project, &repo, false).err().unwrap();
        let failed = e.downcast_ref::<PublishFailed>().unwrap_or_else(|| panic!("not a publish failure: {e:#}"));
        let msg = failed.to_string();
        assert!(msg.contains("Merged `feat` into `main`") && msg.contains("pushed") && msg.contains("Publish failed"), "{msg}");
        // The merge is on the remote.
        let pushed = git(&repo, &["rev-parse", "origin/main"]).unwrap();
        assert!(git(&repo, &["merge-base", "--is-ancestor", &approved, &pushed]).is_ok());
        // Published from the deploy worktree, at the pushed commit.
        let recorded = std::fs::read_to_string(&out).unwrap();
        let (published_dir, published_head) = recorded.split_once(' ').unwrap();
        assert_eq!(Path::new(published_dir), deploy_worktree(&cfg, &project, 11));
        assert_eq!(published_head, pushed);
        // The user's clone is untouched.
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), local);
        assert_eq!(git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(), "main");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `origin.git` and `clone` in `dir`: `main` and `task/<id>` both changed
    /// `f` since their common base. Returns the clone and the branch commit.
    fn conflicting_branch(dir: &Path, id: i64) -> (PathBuf, String) {
        let (origin, repo) = (dir.join("origin.git"), dir.join("clone"));
        let branch = format!("task/{id}");
        std::fs::create_dir_all(dir).unwrap();
        run(dir, &["init", "--bare", "-q", &origin.to_string_lossy()]);
        run(dir, &["clone", "-q", &origin.to_string_lossy(), &repo.to_string_lossy()]);
        run(&repo, &["checkout", "-q", "-B", "main"]);
        let commit = |content: &str, msg: &str| {
            std::fs::write(repo.join("f"), content).unwrap();
            run(&repo, &["commit", "-q", "-a", "-m", msg]);
        };
        std::fs::write(repo.join("f"), "base\n").unwrap();
        run(&repo, &["add", "f"]);
        run(&repo, &["commit", "-q", "-m", "base"]);
        run(&repo, &["checkout", "-q", "-b", &branch]);
        commit("task\n", "task change");
        run(&repo, &["push", "-q", "origin", &branch]);
        run(&repo, &["checkout", "-q", "main"]);
        commit("main\n", "landed on main");
        run(&repo, &["push", "-q", "origin", "main"]);
        let head = git(&repo, &["rev-parse", &branch]).unwrap();
        (repo, head)
    }

    /// Deploys task `id` (in `deploy`, approved at the conflicting commit) with
    /// the fake agent `script` (`""`: project without agent). Returns the task,
    /// the clone and the approved commit.
    fn deploy_conflict(name: &str, id: i64, script: &str) -> (Ctx, TaskDetail, PathBuf, String) {
        use crate::worker::tests::{fake_server, fake_ctx, task, ME};
        use std::sync::{Arc, Mutex};
        let state = Arc::new(Mutex::new(task(id, "deploy", vec![])));
        let (ctx, _) = fake_ctx(name, fake_server(state.clone()), script);
        let (repo, approved) = conflicting_branch(&ctx.cfg.work_dir().join("repo"), id);
        state.lock().unwrap().approved_sha = approved.clone();
        let mut project = project(1, "main", "");
        if script.is_empty() {
            project.agent = NO_AGENT.into();
        }
        let main = git(&repo, &["rev-parse", "origin/main"]).unwrap();
        let t = state.lock().unwrap().clone();
        assert_eq!(t.summary.claimed_by.as_deref(), Some(ME));
        deploy_and_report(&ctx, t, &project, &repo, false, "claude");
        // Never merged: back to review, the base untouched, no deploy worktree left.
        git(&repo, &["fetch", "-q", "origin"]).unwrap();
        assert_eq!(git(&repo, &["rev-parse", "origin/main"]).unwrap(), main);
        assert!(!deploy_worktree(&ctx.cfg, &project, id).exists());
        let t = state.lock().unwrap().clone();
        assert_eq!(t.summary.status, "review", "{:?}", t.log);
        assert!(note(&t).contains("Merge conflict between `task/"), "{}", note(&t));
        assert!(note(&t).contains("Conflicting files: f"), "{}", note(&t));
        (ctx, t, repo, approved)
    }

    /// Note of the last move.
    fn note(t: &TaskDetail) -> String {
        let last_move = t.log.iter().rposition(|l| l.kind == "move").unwrap();
        t.log[..last_move].iter().rev().find(|l| l.kind == "comment").map(|l| l.body.clone()).unwrap_or_default()
    }

    /// The agent rebases onto `origin/main`, keeping both sides of `f`.
    const REBASE: &str = "export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t \
        GIT_EDITOR=true; git fetch -q origin; git rebase -q origin/main >/dev/null 2>&1; \
        printf 'main\\ntask\\n' > f && git add f && git rebase --continue >/dev/null";

    fn rebased_on_main(repo: &Path, id: i64) -> bool {
        let branch = format!("origin/task/{id}");
        git(repo, &["merge-base", "--is-ancestor", "origin/main", &branch]).is_ok()
            && git(repo, &["show", &format!("{branch}:f")]).unwrap() == "main\ntask"
    }

    #[test]
    fn a_merge_conflict_is_rebased_by_the_agent_and_sent_back_to_review() {
        let script = format!("{REBASE} && git push -q --force-with-lease origin task/70");
        let (ctx, t, repo, approved) = deploy_conflict("deploy-rebase", 70, &script);
        assert!(rebased_on_main(&repo, 70));
        assert_ne!(git(&repo, &["rev-parse", "origin/task/70"]).unwrap(), approved);
        let n = note(&t);
        assert!(n.contains("claude rebased `task/70` on `main` and pushed it") && n.contains("approve again"), "{n}");
        assert!(t.log.iter().any(|l| l.body.contains("asked claude to rebase `task/70`")), "{:?}", t.log);
        std::fs::remove_dir_all(ctx.cfg.work_dir()).unwrap();
    }

    #[test]
    fn a_rebase_left_unpushed_by_the_agent_is_pushed_by_the_worker() {
        let (ctx, t, repo, _) = deploy_conflict("deploy-rebase-unpushed", 71, REBASE);
        assert!(rebased_on_main(&repo, 71));
        assert!(note(&t).contains("claude rebased `task/71` on `main` and pushed it"), "{}", note(&t));
        std::fs::remove_dir_all(ctx.cfg.work_dir()).unwrap();
    }

    #[test]
    fn an_unfinished_rebase_is_aborted_and_reported() {
        let script = "git fetch -q origin; git -c user.name=t -c user.email=t@t rebase origin/main; exit 1";
        let (ctx, t, repo, approved) = deploy_conflict("deploy-rebase-unfinished", 72, script);
        assert_eq!(git(&repo, &["rev-parse", "origin/task/72"]).unwrap(), approved, "nothing pushed");
        assert!(note(&t).contains("Automatic rebase failed: claude exited") && note(&t).contains("rebase unfinished"), "{}", note(&t));
        let wt = crate::worker::task_worktree(&ctx.cfg, &project(1, "main", ""), 72);
        assert!(!super::operation_in_progress(&wt), "the rebase was aborted");
        std::fs::remove_dir_all(ctx.cfg.work_dir()).unwrap();
    }

    #[test]
    fn an_agent_that_does_not_rebase_is_reported() {
        let (ctx, t, repo, approved) = deploy_conflict("deploy-rebase-none", 73, "echo 'I give up'");
        assert_eq!(git(&repo, &["rev-parse", "origin/task/73"]).unwrap(), approved);
        let n = note(&t);
        assert!(n.contains("Automatic rebase failed") && n.contains("without rebasing `task/73` on `main`"), "{n}");
        assert!(n.contains("I give up"), "the end of the agent's log is quoted: {n}");
        std::fs::remove_dir_all(ctx.cfg.work_dir()).unwrap();
    }

    #[test]
    fn a_project_without_agent_gets_no_rebase() {
        let (ctx, t, repo, approved) = deploy_conflict("deploy-rebase-noagent", 74, "");
        assert_eq!(git(&repo, &["rev-parse", "origin/task/74"]).unwrap(), approved);
        assert!(!note(&t).contains("Automatic rebase") && !note(&t).contains("and pushed it"), "{}", note(&t));
        assert!(!t.log.iter().any(|l| l.body.contains("asked")), "{:?}", t.log);
        std::fs::remove_dir_all(ctx.cfg.work_dir()).unwrap();
    }
}
