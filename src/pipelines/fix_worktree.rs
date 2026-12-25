//! One git worktree per auto-fix (#265).
//!
//! A fix never works in the main checkout: it gets its own worktree, removed
//! when [`Worktree`] is dropped (success, error, early return or panic). What
//! a killed process leaves behind is removed by the next fix.
//!
//! The worktree has a detached HEAD: no local branch is created, so there is
//! none to clean up and a local branch with the same name is never touched.
//! [`Worktree::push`] names the branch on the remote.

use std::fs::{File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use super::autogen::hidden_env;
use crate::config::Config;
use crate::github::git::{command, is_for};

/// Parent of the worktrees, inside the repo's `.wshm/` directory (like
/// `repro-work`). Not the system temp dir: codex lets the agent write
/// anywhere in `/tmp`, so a fix could change the files of another one, and
/// `/tmp` is often small and kept in memory. The agent and git both work from
/// the worktree root, so the `.wshm/` above it changes neither the sandbox
/// nor the `.wshm/` exclusion of `stage_changes`.
const WORK_DIR: &str = "fix-work";

/// Held while a worktree is created: one fetch at a time (two fetches of the
/// same ref fail), and no cleanup between a new lock file and its lock.
const SETUP_LOCK: &str = "setup.lock";

/// The checkout of one fix. Removed on drop.
#[derive(Debug)]
pub struct Worktree {
    /// Main checkout, only used to run `git worktree` and `git fetch`.
    repo_root: PathBuf,
    path: PathBuf,
    git_dir: PathBuf,
    /// Commit the fix starts from.
    start: String,
    /// What the work of the agent is compared with: `start`, or the tree left
    /// by [`Self::merge`].
    baseline: String,
    /// Commit merged by [`Self::merge`]: second parent of the next commit.
    merged: Option<String>,
    branch: String,
    /// Whether `branch` was on the remote, at `start`.
    on_origin: bool,
    /// Author of the commits, when git has none on this machine.
    identity: Vec<(String, String)>,
    /// Variables git does not get here, see [`hidden_env`].
    hidden: Vec<String>,
    lock_path: PathBuf,
    /// Locked for as long as the fix runs. The system releases the lock when
    /// the process dies, which marks the worktree as a leftover.
    lock: Option<File>,
}

impl Worktree {
    /// Worktree of a new fix: starts from a freshly fetched `origin/<base>`,
    /// pushes to `branch`.
    pub fn for_new_branch(
        config: &Config,
        repo_root: &Path,
        base: &str,
        branch: &str,
    ) -> Result<Self> {
        Self::create(config, repo_root, base, branch, &[])
    }

    /// Worktree of a branch that is already on the remote: starts from a
    /// freshly fetched `origin/<branch>`, pushes new commits on top of it.
    /// `base` is fetched too, for [`Self::merge`].
    pub fn for_existing_branch(
        config: &Config,
        repo_root: &Path,
        branch: &str,
        base: &str,
    ) -> Result<Self> {
        Self::create(config, repo_root, branch, branch, &[base])
    }

    fn create(
        config: &Config,
        repo_root: &Path,
        start: &str,
        branch: &str,
        also: &[&str],
    ) -> Result<Self> {
        let repo_root = plain_path(repo_root.to_path_buf());
        let work = work_dir(&config.wshm_dir)?;

        let setup = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(work.join(SETUP_LOCK))
            .context("Failed to open the auto-fix setup lock")?;
        setup
            .lock()
            .context("Failed to take the auto-fix setup lock")?;

        remove_leftovers(&repo_root, &work);

        for name in [&[start], also].concat() {
            let refspec = format!("+refs/heads/{name}:{}", tracking(name));
            let fetch = ["fetch", "--quiet", "origin", &refspec];
            reach_origin(config, &repo_root, &fetch, |_| Ok(()))
                .with_context(|| format!("Failed to fetch `{name}` from origin"))?;
        }

        let name = unique_name(branch);
        let lock_path = work.join(format!("{name}.lock"));
        let lock = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("Failed to create {}", lock_path.display()))?;
        lock.try_lock()
            .with_context(|| format!("Failed to lock {}", lock_path.display()))?;

        // From here on, an error drops `wt`, which removes what was created.
        let mut wt = Self {
            repo_root,
            path: work.join(&name),
            git_dir: PathBuf::new(),
            start: String::new(),
            baseline: String::new(),
            merged: None,
            branch: branch.to_string(),
            on_origin: start == branch,
            identity: Vec::new(),
            hidden: hidden_env(config),
            lock_path,
            lock: Some(lock),
        };
        run(git(&wt.repo_root)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&wt.path)
            .arg(tracking(start)))
        .context("Failed to create the fix worktree")?;
        wt.git_dir = run(git(&wt.path).args(["rev-parse", "--absolute-git-dir"]))
            .context("Failed to locate the git directory of the fix worktree")?
            .into();
        wt.start = run(wt.git().args(["rev-parse", "--verify", "HEAD"]))
            .context("Failed to read the first commit of the fix worktree")?;
        wt.baseline.clone_from(&wt.start);
        for who in ["AUTHOR", "COMMITTER"] {
            if !has_identity(wt.git(), who) {
                let bot = &config.branding;
                wt.identity.extend([
                    (format!("GIT_{who}_NAME"), bot.name.clone()),
                    (format!("GIT_{who}_EMAIL"), bot.email.clone()),
                ]);
            }
        }
        info!("Fix worktree {} created from {start}", wt.path.display());
        Ok(wt)
    }

    /// Root of the worktree: working directory of the agent and of the tests.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A git command on this worktree, without hooks. The git directory is given
    /// explicitly: the worktree's `.git` is a file that the agent can replace,
    /// and git would then run hooks and settings the agent wrote.
    pub fn git(&self) -> Command {
        let mut cmd = self.git_with_hooks();
        cmd.args(["-c", "core.hooksPath=/dev/null"]);
        cmd
    }

    /// The hooks may run code of the agent: they do not get the secrets.
    fn git_with_hooks(&self) -> Command {
        let mut cmd = git(&self.path);
        for name in &self.hidden {
            cmd.env_remove(name);
        }
        cmd.env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.path)
            .envs(self.identity.iter().map(|(k, v)| (k, v)))
            .args(["-c", "core.fsmonitor=false"]);
        cmd
    }

    /// Folder of the hooks when the agent can write them: with a relative
    /// `core.hooksPath`, it is in the worktree.
    fn hooks_in_worktree(&self) -> Result<Option<String>> {
        let dir = run(self
            .git_with_hooks()
            .args(["rev-parse", "--git-path", "hooks"]))?;
        let dir = self.path.join(dir);
        let Ok(dir) = dir.strip_prefix(&self.path) else {
            return Ok(None);
        };
        let names = dir.components().map(|c| match c {
            Component::Normal(name) => name.to_str(),
            _ => None,
        });
        Ok(names.collect::<Option<Vec<_>>>().map(|n| n.join("/")))
    }

    /// Hooks in the change. Call it once everything is staged.
    pub fn changed_hooks(&self) -> Result<Vec<String>> {
        let Some(dir) = self.hooks_in_worktree()? else {
            return Ok(Vec::new());
        };
        let staged = run(self
            .git()
            .args(["diff", "--cached", "--name-only", "--no-renames", "-z"])
            .args([&self.baseline, "--", &dir]))?;
        Ok(names(&staged))
    }

    /// Files next to the hooks that are not in the change, because git ignores
    /// them or does not see them. The hooks can run them. None at first.
    pub fn hidden_hooks(&self) -> Result<Vec<String>> {
        let Some(dir) = self.hooks_in_worktree()? else {
            return Ok(Vec::new());
        };
        let known = names(&run(self.git().args(["ls-files", "-z", "--", &dir]))?);
        let mut files = Vec::new();
        files_in(&self.path, &dir, &mut files);
        files.retain(|f| !known.contains(f));
        Ok(files)
    }

    /// Repositories in the worktree, except the submodules git set up itself.
    /// `git add` and `git status` run the programs of their settings, once they
    /// are in the index.
    pub fn nested_repos(&self) -> Result<Vec<String>> {
        let index = run(self.git().args(["ls-files", "--stage", "-z"]))?;
        let modules = self.git_dir.join("modules").canonicalize();
        let by_git = |dir: &Path| {
            let link = std::fs::read_to_string(dir.join(".git")).unwrap_or_default();
            let target = dir.join(link.trim_start_matches("gitdir:").trim());
            matches!((target.canonicalize(), &modules), (Ok(t), Ok(m)) if t.starts_with(m))
        };
        Ok(names(&index)
            .iter()
            .filter(|entry| entry.starts_with("160000 "))
            .filter_map(|entry| Some(entry.split_once('\t')?.1.to_string()))
            .filter(|name| {
                let dir = self.path.join(name);
                // A name that is not text cannot be looked up: refused too.
                name.contains(char::REPLACEMENT_CHARACTER)
                    || dir.join(".git").symlink_metadata().is_ok() && !by_git(&dir)
            })
            .collect())
    }

    /// Turn the commits made in the worktree into staged changes.
    pub fn undo_commits(&self) -> Result<()> {
        run(self.git().args(["reset", "--quiet", "--soft", &self.start]))
            .context("Failed to go back to the first commit of the fix")?;
        Ok(())
    }

    /// Commit the worktree starts from.
    pub fn start(&self) -> &str {
        &self.start
    }

    /// Commit or tree the work of the agent is compared with.
    pub fn baseline(&self) -> &str {
        &self.baseline
    }

    /// Merge the fetched `base` in the files and the index. The commit comes
    /// later, with [`Self::commit`]. With conflicts, the files keep their
    /// markers, and the baseline has them too: only what the agent writes
    /// then counts as its change.
    pub fn merge(&mut self, base: &str) -> Result<Merge> {
        let theirs = run(self.git().args(["rev-parse", "--verify", &tracking(base)]))?;
        let common = run(self.git().args(["merge-base", &self.start, &theirs]))
            .with_context(|| format!("No common commit with `{base}`"))?;
        if common == theirs {
            return Ok(Merge::UpToDate);
        }
        // rerere would replay the user's own resolutions.
        let merged = run(self
            .git()
            .args(["-c", "rerere.enabled=false", "merge", "--quiet"])
            .args(["--no-commit", "--no-ff", &theirs]));
        let conflicts = names(&run(self.git().args([
            "diff",
            "--name-only",
            "--diff-filter=U",
            "-z",
        ]))?);
        if conflicts.is_empty() {
            merged.with_context(|| format!("Failed to merge `{base}`"))?;
        }
        run(self.git().args(["add", "-A"]))?;
        self.baseline = run(self.git().arg("write-tree"))?;
        // Forget the merge in progress, keep the files and the index.
        run(self.git().args(["merge", "--quit"]))?;
        self.merged = Some(theirs);
        Ok(if conflicts.is_empty() {
            Merge::Clean
        } else {
            Merge::Conflicts(conflicts)
        })
    }

    /// Commit what is staged; returns the new commit.
    pub fn commit(&self, message: &str) -> Result<String> {
        if let Some(merged) = &self.merged {
            let tree = run(self.git().arg("write-tree"))?;
            let commit = run(self
                .git()
                .args(["commit-tree", &tree, "-p", &self.start, "-p", merged])
                .args(["-m", message]))
            .context("Failed to commit the merge")?;
            run(self.git().args(["reset", "--quiet", "--soft", &commit]))?;
        } else {
            // Without `changed_hooks`, these are the hooks of the base.
            let hidden = self.hidden_hooks()?;
            let mut git = match hidden.first() {
                None => self.git_with_hooks(),
                Some(file) => {
                    warn!("Commit without the git hooks: `{file}` is not from the repository");
                    self.git()
                }
            };
            run(git.args(["commit", "--quiet", "-m", message])).context("Failed to git commit")?;
        }
        run(self.git().args(["rev-parse", "--verify", "HEAD"]))
    }

    /// Push the current commit to the branch on origin (never forced). Not from
    /// the worktree: with a relative `core.hooksPath`, git would run a hook the
    /// agent wrote there.
    pub fn push(&self, config: &Config) -> Result<()> {
        let head = run(self.git().args(["rev-parse", "--verify", "HEAD"]))?;
        let to = format!("refs/heads/{}", self.branch);
        let push = ["push", "--quiet", "origin", &format!("{head}:{to}")];
        let hook = |url: &str| {
            let before = match self.on_origin {
                true => self.start.clone(),
                false => "0".repeat(head.len()),
            };
            let line = format!("{head} {head} {to} {before}\n");
            pre_push(&self.repo_root, &self.git_dir, &self.hidden, url, &line)
        };
        reach_origin(config, &self.repo_root, &push, hook)
            .with_context(|| format!("Failed to push `{}`", self.branch))
    }
}

/// Run `args`, a git fetch or push of origin, in the main checkout.
///
/// First as the user would: their helpers, ssh key and hooks, nothing from
/// wshm. When git has no login that works, again with wshm's token for the
/// forge. In a second command, because the user's helpers would save the token
/// and their hooks could read it. `hook` does what these would have done; it
/// gets the URL of origin.
fn reach_origin(
    config: &Config,
    repo_root: &Path,
    args: &[&str],
    hook: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let push = args[0] == "push";
    let url = run(git(repo_root)
        .args(["remote", "get-url"])
        .args(push.then_some("--push"))
        .arg("origin"))
    .unwrap_or_default();
    let web = url.starts_with("http");
    let login = match web {
        true => super::repro::git_auth_env(config),
        false => Vec::new(),
    };
    let ours = is_for(&login, &url);

    let mut first = git(repo_root);
    if ours {
        silent(&mut first);
    }
    let Err(e) = run(first.args(args)) else {
        return Ok(());
    };
    // Asked again, in English and without hooks: the error above may be in
    // another language, or come from a hook.
    let no_login = run(silent(&mut git(repo_root))
        .args(args)
        .arg("--dry-run")
        .args(push.then_some("--no-verify"))
        .env("LC_ALL", "C"))
    .is_err_and(|e| login_failed(&e));
    if !no_login {
        return Err(e);
    }
    if !ours {
        return Err(e.context(if web && login.is_empty() {
            "git has no login that works for origin, and wshm has no token to lend it (a GitHub \
             App has none for git). Give wshm a token of the forge, or set up a credential \
             helper or an ssh key on this machine"
        } else {
            "git has no login that works for origin, and wshm only gives its token to a web \
             address on the forge of this repository. Change origin with `git remote set-url`, \
             or set up a credential helper or an ssh key on this machine"
        }));
    }

    hook(&url)?;
    // Not `origin`: with a login in its URL, git would use no other.
    let mut bare = reqwest::Url::parse(&url)?;
    let _ = (bare.set_username(""), bare.set_password(None));
    run(command(&login)
        .current_dir(repo_root)
        .args(
            args.iter()
                .map(|a| if *a == "origin" { bare.as_str() } else { a }),
        )
        .arg("--no-recurse-submodules")
        .env("LC_ALL", "C"))
    .map(drop)
    .map_err(|e| {
        let text = e.to_string();
        let refused =
            login_failed(&e) || text.contains("error: 403") || text.contains("' not found");
        e.context(if refused {
            "git has no login that works for origin, and the token of wshm was refused: it must \
             be allowed to read and write code, not only issues and pull requests"
        } else {
            "with the token of wshm"
        })
    })
}

/// Whether git, speaking English, says that it has no login or a wrong one. A
/// login without the needed rights is something else.
fn login_failed(e: &anyhow::Error) -> bool {
    let e = e.to_string();
    [
        "could not read Username",
        "could not read Password",
        "Authentication failed",
        // ssh
        "Could not read from remote",
        "cannot run ssh",
    ]
    .iter()
    .any(|m| e.contains(m))
}

/// Never wait for an answer, on the terminal or in a window.
fn silent(cmd: &mut Command) -> &mut Command {
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GCM_INTERACTIVE", "0")
}

/// Run the pre-push hook of the checkout, as `git push` does, without the
/// variables `hidden`. `line` says what is pushed.
fn pre_push(repo_root: &Path, tmp: &Path, hidden: &[String], url: &str, line: &str) -> Result<()> {
    let help = git(repo_root).args(["hook", "run", "-h"]).output()?;
    if !String::from_utf8_lossy(&[help.stdout, help.stderr].concat()).contains("to-stdin") {
        let hook = run(git(repo_root).args(["rev-parse", "--git-path", "hooks/pre-push"]))?;
        anyhow::ensure!(
            !repo_root.join(&hook).exists(),
            "This repository has a pre-push hook ({hook}). To push with its own token, wshm must \
             run it apart, which needs git 2.40 or later. Update git, or set up a git login on \
             this machine"
        );
        return Ok(());
    }
    let stdin = tmp.join("wshm-pre-push");
    std::fs::write(&stdin, line).with_context(|| format!("Failed to write {}", stdin.display()))?;
    let mut hook = git(repo_root);
    for name in hidden {
        hook.env_remove(name);
    }
    run(silent(&mut hook)
        .args(["hook", "run", "--ignore-missing"])
        .arg(format!("--to-stdin={}", stdin.display()))
        .args(["pre-push", "--", "origin", url]))
    .context("The pre-push hook of the repository failed")?;
    Ok(())
}

/// Result of [`Worktree::merge`].
#[derive(Debug, PartialEq, Eq)]
pub enum Merge {
    /// The branch already has every commit of the base.
    UpToDate,
    Clean,
    /// Files in conflict.
    Conflicts(Vec<String>),
}

/// Every file under `dir` of `root`, as git names them.
fn files_in(root: &Path, dir: &str, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(root.join(dir))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = format!("{dir}/{}", entry.file_name().to_string_lossy());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            files_in(root, &name, found);
        } else {
            found.push(name);
        }
    }
}

/// Entries of a list of git, with `-z`.
fn names(list: &str) -> Vec<String> {
    let names = list.split('\0').filter(|n| !n.is_empty());
    names.map(str::to_string).collect()
}

fn tracking(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

impl Drop for Worktree {
    fn drop(&mut self) {
        remove(&self.repo_root, &self.path, &self.lock_path, || {
            self.lock.take();
        });
    }
}

/// `<wshm_dir>/fix-work`, created if needed. Its own `.gitignore` keeps it out
/// of `git status` in the main checkout when `.wshm/` is not ignored there.
fn work_dir(wshm_dir: &Path) -> Result<PathBuf> {
    let dir = wshm_dir.join(WORK_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    let dir = dir
        .canonicalize()
        .with_context(|| format!("Cannot resolve {}", dir.display()))?;
    let dir = plain_path(dir);
    std::fs::write(dir.join(".gitignore"), "*\n")
        .with_context(|| format!("Failed to write in {}", dir.display()))?;
    Ok(dir)
}

/// Remove the worktrees of dead processes. A lock file is created before its
/// worktree and deleted after it, so the lock files list every worktree. Call
/// it with the setup lock held.
fn remove_leftovers(repo_root: &Path, work: &Path) {
    let Ok(entries) = std::fs::read_dir(work) else {
        return;
    };
    for lock_path in entries.flatten().map(|e| e.path()) {
        if lock_path.extension().is_none_or(|e| e != "lock") || lock_path.ends_with(SETUP_LOCK) {
            continue;
        }
        let Ok(lock) = OpenOptions::new().write(true).open(&lock_path) else {
            continue;
        };
        // Any error counts as "in use": when in doubt, keep it.
        if lock.try_lock().is_err() {
            continue;
        }
        let path = lock_path.with_extension("");
        info!("Removing leftover fix worktree {}", path.display());
        remove(repo_root, &path, &lock_path, || drop(lock));
    }
}

/// Remove a worktree, then its lock file. The files go first: git refuses to
/// remove a worktree whose `.git` file was changed.
fn remove(repo_root: &Path, path: &Path, lock_path: &Path, unlock: impl FnOnce()) {
    if let Err(e) = std::fs::remove_dir_all(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            // The lock file stays: the next fix tries again.
            warn!("Failed to remove fix worktree {}: {e}", path.display());
            return;
        }
    }
    // Only this entry, never `git worktree prune`: the user may have other
    // worktrees whose directory is missing for now.
    if let Err(e) = run(git(repo_root)
        .args(["worktree", "remove", "--force", "--force"])
        .arg(path))
    {
        debug!("git worktree remove {}: {e:#}", path.display());
    }
    unlock();
    if let Err(e) = std::fs::remove_file(lock_path) {
        debug!("Failed to remove {}: {e}", lock_path.display());
    }
}

/// Directory name: the branch, readable, plus a random suffix.
fn unique_name(branch: &str) -> String {
    let readable: String = branch
        .chars()
        .take(40)
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("{readable}-{:08x}", rand::random::<u32>())
}

/// `canonicalize` returns `\\?\C:\...` on Windows, a form that git does not
/// accept everywhere: back to `C:\...`. Other paths are unchanged.
fn plain_path(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir);
    cmd
}

/// Whether git has an identity to sign as `who` (AUTHOR or COMMITTER). Without
/// `useConfigOnly`, git makes one up with the names of the account and of the
/// machine, which would then be published.
fn has_identity(mut git: Command, who: &str) -> bool {
    let var = format!("GIT_{who}_IDENT");
    run(git.args(["-c", "user.useConfigOnly=true", "var", &var])).is_ok()
}

/// Run a git command, return its trimmed output. The error has its message.
fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().context("Failed to run git")?;
    if !out.status.success() {
        anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Real repositories for the auto-fix tests, no network.
#[cfg(test)]
pub(crate) mod test_repo {
    use super::*;

    pub struct Repos {
        dir: PathBuf,
        /// Main checkout: on branch `work`, with a commit that is not pushed
        /// and uncommitted changes (staged, unstaged, untracked).
        pub main: PathBuf,
        before: Vec<String>,
    }

    pub fn git_ok(dir: &Path, args: &[&str]) -> String {
        run(git(dir).args(args)).unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
    }

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    /// Run the test `name` again in a process of its own: an empty HOME, first
    /// in PATH, and `s3cr3t` as the Gitea token of wshm. Returns this HOME there,
    /// and `None` in the first process, where the test is then over.
    #[cfg(unix)]
    pub fn alone(module: &str, name: &str) -> Option<PathBuf> {
        if let Some(home) = std::env::var_os("WSHM_TEST_HOME") {
            return Some(home.into());
        }
        let home = std::env::temp_dir().join(format!("wshm-home-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&home).unwrap();
        let (_, module) = module.split_once("::").unwrap();
        let path = std::env::var("PATH").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        for var in crate::pipelines::autogen::FORGE_TOKEN_ENV {
            child.env_remove(var);
        }
        let out = child
            .args(["--exact", &format!("{module}::{name}"), "--nocapture"])
            .env("WSHM_TEST_HOME", &home)
            .env("HOME", &home)
            .env("PATH", format!("{}:{path}", home.display()))
            .env("GITEA_TOKEN", "s3cr3t")
            .env("WSHM_ALLOW_HTTP_FORGE", "1")
            .env("WSHM_FORGE_HOSTS", "127.0.0.1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // Not everyone's git speaks English.
            .env("LANG", "fr_FR.UTF-8")
            .env_remove("LC_ALL")
            .output()
            .unwrap();
        std::fs::remove_dir_all(&home).ok();
        let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
        None
    }

    #[cfg(unix)]
    pub fn write_script(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write(path, &format!("#!/bin/sh\n{text}\n"));
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Origin served as `o/r` by `git http-backend`, for these logins only.
    #[cfg(unix)]
    pub struct Forge {
        pub url: String,
        /// The login of each request that had one.
        logins: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[cfg(unix)]
    impl Forge {
        const LOGINS: [&str; 3] = ["wshm:s3cr3t", "alice:pw", "reader:pw"];

        /// Users seen since the last call, each one once.
        pub fn users(&self) -> Vec<String> {
            let mut users = std::mem::take(&mut *self.logins.lock().unwrap());
            users.sort();
            users.dedup();
            users
        }

        fn answer(
            mut stream: &std::net::TcpStream,
            root: &Path,
            logins: &std::sync::Mutex<Vec<String>>,
        ) -> std::io::Result<()> {
            use base64::Engine as _;
            use std::io::{BufRead, BufReader, Read, Write};
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            reader.read_line(&mut request)?;
            let mut headers = std::collections::HashMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line)?;
                let Some((name, value)) = line.split_once(':') else {
                    break;
                };
                headers.insert(name.to_lowercase(), value.trim().to_string());
            }
            let header = |name: &str| headers.get(name).map_or("", String::as_str);
            let basic = header("authorization").trim_start_matches("Basic ");
            let login = base64::engine::general_purpose::STANDARD.decode(basic);
            let login = String::from_utf8(login.unwrap_or_default()).unwrap_or_default();
            let user = login.split(':').next().unwrap_or("").to_string();
            let refuse = |status: &str| {
                format!(
                    "HTTP/1.1 {status}\r\nWWW-Authenticate: Basic\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                )
            };
            if !user.is_empty() {
                logins.lock().unwrap().push(user.clone());
                // The git command is still running.
                let ps = Command::new("ps")
                    .args(["axww", "-o", "command"])
                    .output()?;
                let ps = String::from_utf8_lossy(&ps.stdout);
                let shown = ps.lines().any(|l| {
                    let program = l.split(' ').next().and_then(|p| p.rsplit('/').next());
                    program.is_some_and(|p| p.starts_with("git") || p == "sh")
                        && (l.contains("s3cr3t") || l.contains("d3NobTpzM2NyM3Q"))
                });
                if shown {
                    logins.lock().unwrap().push("on a command line".into());
                }
            }
            if !Self::LOGINS.contains(&login.as_str()) {
                return stream.write_all(refuse("401 Unauthorized").as_bytes());
            }
            if user == "reader" && request.contains("git-receive-pack") {
                return stream.write_all(refuse("403 Forbidden").as_bytes());
            }
            let mut body = vec![0; header("content-length").parse().unwrap_or(0)];
            reader.read_exact(&mut body)?;

            let mut words = request.split(' ');
            let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let mut cgi = Command::new("git")
                .arg("http-backend")
                .env("GIT_PROJECT_ROOT", root)
                .env("GIT_HTTP_EXPORT_ALL", "1")
                .env("REMOTE_USER", &user)
                .env("REQUEST_METHOD", method)
                .env("PATH_INFO", path.replace("/o/r.git", "/origin.git"))
                .env("QUERY_STRING", query)
                .env("CONTENT_TYPE", header("content-type"))
                .env("HTTP_CONTENT_ENCODING", header("content-encoding"))
                .env("GIT_PROTOCOL", header("git-protocol"))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()?;
            cgi.stdin.take().unwrap().write_all(&body)?;
            let out = cgi.wait_with_output()?.stdout;
            let end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(0);
            let head = String::from_utf8_lossy(&out[..end]);
            let status = head.lines().find_map(|l| l.strip_prefix("Status: "));
            let body = &out[end + 4..];
            write!(
                stream,
                "HTTP/1.1 {}\r\n{head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                status.unwrap_or("200 OK"),
                body.len()
            )?;
            stream.write_all(body)
        }
    }

    impl Repos {
        pub fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("wshm-fix-{:x}", rand::random::<u64>()));
            std::fs::create_dir_all(&dir).unwrap();
            let dir = plain_path(dir.canonicalize().unwrap());
            git_ok(&dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
            let main = dir.join("main");
            let mut repos = Self {
                before: Vec::new(),
                main: main.clone(),
                dir,
            };
            repos.clone_to("main");
            write(&main.join("a.txt"), "one\n");
            write(&main.join("b.txt"), "one\n");
            git_ok(&main, &["add", "-A"]);
            git_ok(&main, &["commit", "-q", "-m", "init"]);
            git_ok(&main, &["push", "-q", "origin", "HEAD:refs/heads/main"]);

            git_ok(&main, &["checkout", "-q", "-b", "work"]);
            write(&main.join("local.txt"), "not pushed\n");
            git_ok(&main, &["add", "-A"]);
            git_ok(&main, &["commit", "-q", "-m", "local work"]);
            write(&main.join("a.txt"), "staged\n");
            git_ok(&main, &["add", "a.txt"]);
            write(&main.join("b.txt"), "unstaged\n");
            write(&main.join("new.txt"), "untracked\n");
            repos.before = repos.state();
            repos
        }

        /// Another clone of origin, with an identity to commit.
        pub fn clone_to(&self, name: &str) -> PathBuf {
            let mut args = vec!["clone", "-q"];
            for setting in [
                "user.name=t",
                "user.email=t@t",
                "commit.gpgsign=false",
                "core.autocrlf=false",
            ] {
                args.extend(["-c", setting]);
            }
            args.extend(["origin.git", name]);
            git_ok(&self.dir, &args);
            self.dir.join(name)
        }

        /// Push a commit to `branch` from another clone.
        pub fn push_elsewhere(&self, branch: &str, file: &str, text: &str) {
            let name = format!("other-{:x}", rand::random::<u32>());
            let clone = self.clone_to(&name);
            if self.on_origin(branch) {
                git_ok(&clone, &["checkout", "-q", "--detach"]);
                git_ok(&clone, &["fetch", "-q", "origin", branch]);
                git_ok(&clone, &["reset", "-q", "--hard", "FETCH_HEAD"]);
            }
            write(&clone.join(file), text);
            git_ok(&clone, &["add", "-A"]);
            git_ok(&clone, &["commit", "-q", "-m", "elsewhere"]);
            let to = format!("HEAD:refs/heads/{branch}");
            git_ok(&clone, &["push", "-q", "origin", &to]);
        }

        pub fn wshm_dir(&self) -> PathBuf {
            self.main.join(".wshm")
        }

        pub fn config(&self) -> Config {
            Config {
                wshm_dir: self.wshm_dir(),
                ..Config::default()
            }
        }

        #[cfg(unix)]
        pub fn serve(&self) -> Forge {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let logins = std::sync::Arc::default();
            let (root, seen) = (self.dir.clone(), std::sync::Arc::clone(&logins));
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    // An error here is an error of the client: it reports it.
                    Forge::answer(&stream, &root, &seen).ok();
                }
            });
            Forge { url, logins }
        }

        /// [`Self::config`] of the repo `o/r` on this Gitea.
        #[cfg(unix)]
        pub fn config_on(&self, url: &str) -> Config {
            Config {
                git_provider: Some("gitea".into()),
                git_url: Some(url.into()),
                repo_owner: "o".into(),
                repo_name: "r".into(),
                ..self.config()
            }
        }

        pub fn on_origin(&self, branch: &str) -> bool {
            let found = git_ok(&self.dir.join("origin.git"), &["branch", "--list", branch]);
            !found.is_empty()
        }

        /// A file of a branch on origin.
        pub fn origin_file(&self, branch: &str, file: &str) -> String {
            let spec = format!("{branch}:{file}");
            git_ok(&self.dir.join("origin.git"), &["show", &spec])
        }

        /// Commit of a branch on origin.
        pub fn origin_sha(&self, branch: &str) -> String {
            git_ok(&self.dir.join("origin.git"), &["rev-parse", branch])
        }

        /// First line of the message of the last commit of a branch on origin.
        pub fn origin_subject(&self, branch: &str) -> String {
            let args = ["log", "-1", "--format=%s", branch];
            git_ok(&self.dir.join("origin.git"), &args)
        }

        /// Commits of a branch on origin that `main` does not have.
        pub fn commits_ahead(&self, branch: &str) -> usize {
            let range = format!("main..{branch}");
            git_ok(&self.dir.join("origin.git"), &["rev-list", &range])
                .lines()
                .count()
        }

        /// What a fix must not change: branch, commit, local branches, index,
        /// working tree.
        fn state(&self) -> Vec<String> {
            let mut state: Vec<String> = [
                &["symbolic-ref", "HEAD"][..],
                &["rev-parse", "HEAD"],
                &["for-each-ref", "refs/heads", "refs/stash"],
                &["status", "--porcelain", "--untracked-files=all"],
                // The tests change the settings of git.
                &["diff", "--no-ext-diff", "--no-color", "--cached"],
                &["diff", "--no-ext-diff", "--no-color"],
            ]
            .iter()
            .map(|args| git_ok(&self.main, args))
            .collect();
            state.push(std::fs::read_to_string(self.main.join("new.txt")).unwrap());
            state
        }

        pub fn assert_main_untouched(&self) {
            assert_eq!(self.before, self.state(), "the main checkout changed");
        }

        /// No worktree left, on disk or in git.
        pub fn assert_no_worktree(&self) {
            assert_eq!(self.worktrees(), Vec::<PathBuf>::new());
            let list = git_ok(&self.main, &["worktree", "list", "--porcelain"]);
            assert_eq!(list.matches("worktree ").count(), 1, "{list}");
        }

        /// Files and directories of `fix-work`, except its two own files.
        pub fn worktrees(&self) -> Vec<PathBuf> {
            std::fs::read_dir(self.wshm_dir().join(WORK_DIR))
                .map(|rd| rd.flatten().map(|e| e.path()).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter()
                .filter(|p| !p.ends_with(".gitignore") && !p.ends_with(SETUP_LOCK))
                .collect()
        }
    }

    impl Drop for Repos {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_repo::{git_ok, Repos};
    use super::*;

    fn new_fix(repos: &Repos, branch: &str) -> Result<Worktree> {
        Worktree::for_new_branch(&repos.config(), &repos.main, "main", branch)
    }

    fn commit(wt: &Worktree, file: &str, text: &str) {
        std::fs::write(wt.path().join(file), text).unwrap();
        run(wt.git().args(["add", "-A"])).unwrap();
        run(wt.git().args(["commit", "-q", "-m", "fix"])).unwrap();
    }

    fn read(wt: &Worktree, file: &str) -> String {
        std::fs::read_to_string(wt.path().join(file)).unwrap()
    }

    /// Leave a worktree behind, as a killed process does.
    fn crash(mut wt: Worktree) -> PathBuf {
        let path = wt.path.clone();
        // Unlocked explicitly: a git command being started by another test may
        // hold a copy of the handle for an instant.
        wt.lock.take().unwrap().unlock().unwrap();
        std::mem::forget(wt);
        path
    }

    /// Git makes up `user@machine` when nothing is set: not an identity.
    #[test]
    fn a_made_up_identity_is_not_one() {
        let repos = Repos::new();
        let dir = repos.wshm_dir().join("plain");
        std::fs::create_dir_all(&dir).unwrap();
        git_ok(&dir, &["init", "-q"]);
        let alone = || {
            let mut cmd = git(&dir);
            for name in ["AUTHOR", "COMMITTER"] {
                cmd.env_remove(format!("GIT_{name}_NAME"))
                    .env_remove(format!("GIT_{name}_EMAIL"));
            }
            cmd.env_remove("EMAIL")
                .env("GIT_CONFIG_GLOBAL", dir.join("none"))
                .env("GIT_CONFIG_NOSYSTEM", "1");
            cmd
        };
        for who in ["AUTHOR", "COMMITTER"] {
            assert!(!has_identity(alone(), who), "{who}");
        }
        git_ok(&dir, &["config", "user.name", "t"]);
        assert!(!has_identity(alone(), "AUTHOR"), "no address");
        git_ok(&dir, &["config", "user.email", "t@t"]);
        for who in ["AUTHOR", "COMMITTER"] {
            assert!(has_identity(alone(), who), "{who}");
        }
    }

    #[test]
    fn new_branch_starts_from_fetched_base_and_leaves_main_alone() {
        let repos = Repos::new();
        // Pushed after the last fetch of the main checkout.
        repos.push_elsewhere("main", "a.txt", "two\n");

        let wt = new_fix(&repos, "wshm/fix-1").unwrap();
        assert!(wt
            .path()
            .starts_with(repos.wshm_dir().canonicalize().map(plain_path).unwrap()));
        assert_eq!(read(&wt, "a.txt"), "two\n", "fresh origin/main");
        assert!(!wt.path().join("local.txt").exists());
        assert!(!wt.path().join("new.txt").exists());
        repos.assert_main_untouched();

        commit(&wt, "fix.txt", "fixed\n");
        wt.push(&repos.config()).unwrap();
        repos.assert_main_untouched();
        drop(wt);

        repos.assert_no_worktree();
        repos.assert_main_untouched();
        assert_eq!(repos.origin_file("wshm/fix-1", "fix.txt"), "fixed");
    }

    /// A local branch with the name of the fix branch may hold work.
    #[test]
    fn local_branch_of_the_same_name_is_kept() {
        let repos = Repos::new();
        git_ok(&repos.main, &["branch", "wshm/fix-1", "work"]);
        let before = git_ok(&repos.main, &["rev-parse", "wshm/fix-1"]);
        let wt = new_fix(&repos, "wshm/fix-1").unwrap();
        commit(&wt, "fix.txt", "fixed\n");
        wt.push(&repos.config()).unwrap();
        drop(wt);
        assert_eq!(before, git_ok(&repos.main, &["rev-parse", "wshm/fix-1"]));
        repos.assert_no_worktree();
    }

    #[test]
    fn existing_branch_continues_from_the_remote_commit() {
        let repos = Repos::new();
        repos.push_elsewhere("wshm/fix-2", "fix.txt", "round one\n");
        let open = || {
            Worktree::for_existing_branch(&repos.config(), &repos.main, "wshm/fix-2", "main")
                .unwrap()
        };

        let wt = open();
        assert_eq!(read(&wt, "fix.txt"), "round one\n");
        commit(&wt, "more.txt", "round two\n");
        wt.push(&repos.config()).unwrap();
        drop(wt);
        assert_eq!(repos.origin_file("wshm/fix-2", "fix.txt"), "round one");
        assert_eq!(repos.origin_file("wshm/fix-2", "more.txt"), "round two");

        // Someone pushes during the round: refused, their commit is kept.
        let wt = open();
        repos.push_elsewhere("wshm/fix-2", "human.txt", "review\n");
        commit(&wt, "late.txt", "round three\n");
        assert!(wt.push(&repos.config()).is_err());
        drop(wt);
        assert_eq!(repos.origin_file("wshm/fix-2", "human.txt"), "review");

        repos.assert_no_worktree();
        repos.assert_main_untouched();
    }

    #[test]
    fn a_missing_branch_is_an_error_and_leaves_nothing() {
        let repos = Repos::new();
        let err =
            Worktree::for_existing_branch(&repos.config(), &repos.main, "wshm/fix-404", "main")
                .unwrap_err();
        assert!(format!("{err:#}").contains("wshm/fix-404"), "{err:#}");
        repos.assert_no_worktree();
        repos.assert_main_untouched();
    }

    #[test]
    fn removed_on_panic() {
        let repos = Repos::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let wt = new_fix(&repos, "wshm/fix-3").unwrap();
            assert!(wt.path().exists());
            panic!("agent crashed");
        }));
        assert!(result.is_err());
        repos.assert_no_worktree();
        repos.assert_main_untouched();
    }

    #[test]
    fn next_fix_removes_leftovers_but_not_live_worktrees() {
        let repos = Repos::new();
        let live = new_fix(&repos, "wshm/fix-4").unwrap();
        std::fs::write(live.path().join("a.txt"), "in progress\n").unwrap();
        let dead = crash(new_fix(&repos, "wshm/fix-5").unwrap());
        assert!(dead.exists());

        let next = new_fix(&repos, "wshm/fix-5").unwrap();
        assert!(!dead.exists(), "the leftover is removed");
        assert_eq!(read(&live, "a.txt"), "in progress\n");
        // Both still work as git worktrees.
        commit(&live, "fix.txt", "4\n");
        commit(&next, "fix.txt", "5\n");
        live.push(&repos.config()).unwrap();
        next.push(&repos.config()).unwrap();
        drop((live, next));

        assert_eq!(repos.origin_file("wshm/fix-4", "fix.txt"), "4");
        assert_eq!(repos.origin_file("wshm/fix-5", "fix.txt"), "5");
        repos.assert_no_worktree();
        repos.assert_main_untouched();
    }

    /// The agent can write to the worktree's `.git` file. Commands of
    /// `Worktree::git` must not follow it, and cleanup must still work.
    #[test]
    fn a_replaced_git_file_is_ignored() {
        let repos = Repos::new();
        let wt = new_fix(&repos, "wshm/fix-6").unwrap();
        std::fs::remove_file(wt.path().join(".git")).unwrap();
        git_ok(wt.path(), &["init", "-q", "-b", "evil"]);
        std::fs::write(wt.path().join("fix.txt"), "x\n").unwrap();

        run(wt.git().args(["add", "-A"])).unwrap();
        let staged = run(wt.git().args(["diff", "--cached", "--name-only"])).unwrap();
        assert_eq!(staged, "fix.txt", "compared with origin/main");
        drop(wt);
        repos.assert_no_worktree();
        repos.assert_main_untouched();
    }

    #[test]
    fn plain_path_drops_the_windows_prefix_of_drives_only() {
        let plain = |p: &str| plain_path(PathBuf::from(p));
        assert_eq!(plain(r"\\?\C:\repo"), PathBuf::from(r"C:\repo"));
        for p in [r"\\?\UNC\host\share", r"C:\repo", "/home/u/repo"] {
            assert_eq!(plain(p), PathBuf::from(p));
        }
    }
}

/// Logins, hooks and what the agent can do to them.
#[cfg(all(test, unix))]
mod login_tests {
    use super::test_repo::{alone, git_ok, write_script, Forge, Repos};
    use super::*;

    const BRANCH: &str = "wshm/fix-1";

    /// The checkout of a user: its origin is on a forge that asks for a login.
    struct User {
        home: PathBuf,
        repos: Repos,
        forge: Forge,
        config: Config,
    }

    impl User {
        fn new(home: PathBuf) -> Self {
            let repos = Repos::new();
            let forge = repos.serve();
            let config = repos.config_on(&forge.url);
            let user = Self {
                home,
                repos,
                forge,
                config,
            };
            user.origin_at(&format!("{}/o/r.git", user.forge.url));
            user
        }

        fn git(&self, args: &[&str]) -> String {
            git_ok(&self.repos.main, args)
        }

        fn origin_at(&self, url: &str) {
            self.git(&["remote", "set-url", "origin", url]);
        }

        fn write(&self, file: &str, text: &str) {
            std::fs::write(self.home.join(file), text).unwrap();
        }

        /// What git, a hook or an askpass wrote in the file, now removed.
        fn take(&self, file: &str) -> String {
            let text = std::fs::read_to_string(self.home.join(file)).unwrap_or_default();
            std::fs::remove_file(self.home.join(file)).ok();
            text
        }

        /// Saved with `credential.helper = store`.
        fn login(&self, login: &str) {
            let host = self.forge.url.trim_start_matches("http://");
            self.write(".gitconfig", "[credential]\n\thelper = store\n");
            self.write(".git-credentials", &format!("http://{login}@{host}\n"));
        }

        fn hook(&self, name: &str, text: &str) {
            write_script(&self.repos.main.join(".git/hooks").join(name), text);
        }

        /// Run `first` before each git command.
        fn wrap_git(&self, first: &str) {
            let git = run(Command::new("sh").args(["-c", "command -v git"])).unwrap();
            write_script(
                &self.home.join("git"),
                &format!("{first}\nexec {git} \"$@\""),
            );
        }

        /// A fix of the issue: `agent` works between the fetch and the commit.
        fn fix_with(&self, agent: impl Fn(&Path)) -> Result<()> {
            let wt = Worktree::for_new_branch(&self.config, &self.repos.main, "main", BRANCH)?;
            std::fs::write(wt.path().join("fix.txt"), "fixed\n").unwrap();
            agent(wt.path());
            run(wt.git().args(["add", "-A"]))?;
            wt.commit("fix")?;
            wt.push(&self.config)
        }

        /// The error of a fix, or "" when it was pushed. The branch is gone
        /// afterwards.
        fn fix(&self) -> String {
            let done = self.fix_with(|_| ());
            assert_eq!(done.is_ok(), self.repos.on_origin(BRANCH), "{done:?}");
            if done.is_ok() {
                let origin = self.repos.main.with_file_name("origin.git");
                git_ok(
                    &origin,
                    &["update-ref", "-d", &format!("refs/heads/{BRANCH}")],
                );
            }
            done.map_or_else(|e| format!("{e:#}"), |()| String::new())
        }
    }

    #[test]
    fn the_login_of_the_user_comes_first() {
        let Some(home) = alone(module_path!(), "the_login_of_the_user_comes_first") else {
            return;
        };
        let user = User::new(home);
        user.login("alice:pw");
        user.hook("pre-push", "env >> $HOME/hook");
        assert_eq!(user.fix(), "");
        assert_eq!(user.forge.users(), ["alice"]);
        let hook = user.take("hook");
        assert_eq!(hook.matches("\nHOME=").count(), 1, "{hook}");
        assert!(!hook.contains("WSHM_GIT_"), "{hook}");

        // It no longer works: wshm lends its own, which nobody saves. The
        // words of this git are of no help, except in English.
        user.login("alice:old");
        user.wrap_git("[ \"$LC_ALL\" = C ] || exec 2>/dev/null");
        assert_eq!(user.fix(), "");
        assert_eq!(user.forge.users(), ["alice", "wshm"]);
        assert!(!user.take(".git-credentials").contains("s3cr3t"));

        // The same, with a login in the URL.
        let host = user.forge.url.trim_start_matches("http://");
        user.origin_at(&format!("http://alice:old@{host}/o/r.git"));
        assert_eq!(user.fix(), "");
        assert_eq!(user.forge.users(), ["alice", "wshm"]);
    }

    /// The token of wshm is not a way around a refusal.
    #[test]
    fn a_refusal_is_not_a_missing_login() {
        let Some(home) = alone(module_path!(), "a_refusal_is_not_a_missing_login") else {
            return;
        };
        let user = User::new(home);
        user.login("reader:pw");
        assert!(user.fix().contains("403"));
        assert_eq!(user.forge.users(), ["reader"], "no right to push");

        user.login("alice:pw");
        user.hook("pre-push", "echo not today >&2; exit 1");
        assert!(user.fix().contains("not today"));
        assert_eq!(user.forge.users(), ["alice"], "refused by a hook");
        user.hook("pre-push", "");
        let protected = user
            .repos
            .main
            .with_file_name("origin.git/hooks/pre-receive");
        write_script(&protected, "exit 1");
        assert!(user.fix().contains("pre-receive hook declined"));
        assert_eq!(user.forge.users(), ["alice"], "protected branch");
    }

    /// With wshm's token too, but they do not get it.
    #[test]
    fn the_pre_push_hook_runs_before_wshm_pushes() {
        let Some(home) = alone(module_path!(), "the_pre_push_hook_runs_before_wshm_pushes") else {
            return;
        };
        let user = User::new(home);
        user.hook(
            "pre-push",
            &format!(
                "echo \"args: $*\" >> $HOME/hook; cat >> $HOME/hook; env >> $HOME/hook\n\
                 printf 'url={}\\n\\n' | git credential fill >> $HOME/hook 2>&1; true",
                user.forge.url
            ),
        );
        assert_eq!(user.fix(), "");
        assert_eq!(user.forge.users(), ["wshm"]);
        let hook = user.take("hook");
        let args = format!("args: origin {}/o/r.git\n", user.forge.url);
        assert_eq!(hook.matches(&args).count(), 1, "{hook}");
        let line = hook.lines().nth(1).unwrap().split(' ').collect::<Vec<_>>();
        let (new, to) = ("0".repeat(line[1].len()), format!("refs/heads/{BRANCH}"));
        assert_eq!(line[2..], [to.as_str(), &new], "{hook}");
        for secret in ["s3cr3t", "d3NobTpzM2NyM3Q", "WSHM_GIT_"] {
            assert!(!hook.contains(secret), "{secret} in {hook}");
        }

        user.hook("pre-push", "echo not today >&2; exit 1");
        assert!(user.fix().contains("not today"));
        // The fetch needs the token.
        assert_eq!(user.forge.users(), ["wshm"]);

        // Before 2.40, git cannot run a hook apart.
        user.wrap_git("[ \"$1\" = hook ] && exit 1");
        assert!(user.fix().contains("git 2.40 or later"));
        std::fs::remove_file(user.repos.main.join(".git/hooks/pre-push")).unwrap();
        assert_eq!(user.fix(), "");
    }

    /// `core.hooksPath` may be relative (husky): the hooks are then files that
    /// the agent can write, and hide with a `.gitignore`.
    #[test]
    fn hooks_of_the_agent_do_not_run_on_commit_or_push() {
        let Some(home) = alone(
            module_path!(),
            "hooks_of_the_agent_do_not_run_on_commit_or_push",
        ) else {
            return;
        };
        let user = User::new(home);
        user.git(&["config", "core.hooksPath", ".husky"]);
        write_script(
            &user.repos.main.join(".husky/pre-push"),
            "echo user >> $HOME/hook",
        );
        for login in ["", "alice:pw"] {
            if !login.is_empty() {
                user.login(login);
            }
            user.fix_with(|dir| {
                std::fs::write(dir.join(".gitignore"), ".husky\n").unwrap();
                write_script(&dir.join(".husky/pre-push"), "echo agent >> $HOME/hook");
                write_script(&dir.join(".husky/pre-commit"), "env >> $HOME/commit");
                std::fs::write(dir.join("fix.txt"), format!("fixed {login}\n")).unwrap();
            })
            .unwrap();
            assert_eq!(user.take("hook"), "user\n");
            assert_eq!(user.take("commit"), "");
            let origin = user.repos.main.with_file_name("origin.git");
            git_ok(
                &origin,
                &["update-ref", "-d", &format!("refs/heads/{BRANCH}")],
            );
        }
    }

    /// With a token, git does not wait for an answer. Without one, it asks as
    /// it always did.
    #[test]
    fn nobody_is_asked_when_wshm_has_a_token() {
        let Some(home) = alone(module_path!(), "nobody_is_asked_when_wshm_has_a_token") else {
            return;
        };
        let mut user = User::new(home);
        let answer =
            "echo asked >> $HOME/asked\ncase \"$1\" in *sername*) echo alice;; *) echo pw;; esac";
        write_script(&user.home.join("ask"), answer);
        user.write(".gitconfig", "[core]\n\taskPass = ask\n");
        assert_eq!(user.fix(), "");
        assert_eq!(
            (user.take("asked").as_str(), user.forge.users()),
            ("", vec!["wshm".to_string()])
        );

        // The token of the other forges is not for this one.
        user.config.git_provider = Some("gitlab".into());
        assert_eq!(user.fix(), "");
        assert!(user.take("asked").contains("asked"));
        assert_eq!(user.forge.users(), ["alice"]);

        user.write(".gitconfig", "");
        let e = user.fix();
        assert!(
            e.contains("wshm has no token") && e.contains("credential helper"),
            "{e}"
        );
    }

    #[test]
    fn the_token_stays_on_the_forge() {
        let Some(home) = alone(module_path!(), "the_token_stays_on_the_forge") else {
            return;
        };
        let user = User::new(home);
        let ours = format!("{}/o/r.git", user.forge.url);
        let other = user.repos.serve();
        let theirs = format!("{}/o/r.git", other.url);

        // Another address, given or put in place by `insteadOf`.
        user.origin_at(&theirs);
        let e = user.fix();
        assert!(e.contains("git remote set-url"), "{e}");
        user.origin_at(&ours);
        let instead = format!("url.{}.insteadOf", other.url);
        user.git(&["config", &instead, &user.forge.url]);
        let e = user.fix();
        assert!(e.contains("git remote set-url"), "{e}");
        user.git(&["config", "--unset", &instead]);

        // Another host for the push only.
        user.git(&["remote", "set-url", "--push", "origin", &theirs]);
        let e = user.fix();
        assert!(
            e.contains("Failed to push") && e.contains("git remote set-url"),
            "{e}"
        );
        assert_eq!(user.forge.users(), ["wshm"], "the fetch");
        assert_eq!(other.users(), Vec::<String>::new());

        // The forge sends git elsewhere.
        let (elsewhere, requests) = crate::github::git::tests::public_forge();
        let (moved, _) = crate::github::git::tests::moved_forge(elsewhere, true);
        let moved = format!("http://127.0.0.1:{moved}");
        let user = User {
            config: user.repos.config_on(&moved),
            ..user
        };
        user.origin_at(&format!("{moved}/o/r.git"));
        assert_ne!(user.fix(), "");
        assert_eq!(requests.logins(), Vec::<String>::new());
    }

    #[test]
    fn ssh_is_left_alone() {
        let Some(home) = alone(module_path!(), "ssh_is_left_alone") else {
            return;
        };
        let user = User::new(home);
        let origin = user.repos.main.with_file_name("origin.git");
        user.origin_at(&format!("ssh://git@127.0.0.1{}", origin.display()));
        user.git(&["config", "core.sshCommand", "fake-ssh"]);
        // The last argument is the command to run on the server, or a host with
        // `-G`: git looks for the kind of ssh.
        let ssh = "[ \"$1\" = -G ] && exit 0\n\
                   { echo call; env; } >> $HOME/ssh; for last; do :; done; exec sh -c \"$last\"";
        write_script(&user.home.join("fake-ssh"), ssh);
        assert_eq!(user.fix(), "");
        let env = user.take("ssh");
        assert_eq!(
            env.matches("\nHOME=").count(),
            2,
            "one fetch, one push: {env}"
        );
        assert!(
            !env.contains("WSHM_GIT_") && !env.contains("GIT_ASKPASS"),
            "{env}"
        );

        write_script(&user.home.join("fake-ssh"), "exit 255");
        // The words of this git are of no help, except in English.
        user.wrap_git("[ \"$LC_ALL\" = C ] || exec 2>/dev/null");
        let e = user.fix();
        assert!(e.contains("ssh key on this machine"), "{e}");
    }
}
