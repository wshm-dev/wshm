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
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use tracing::{debug, info, warn};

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
    lock_path: PathBuf,
    /// Locked for as long as the fix runs. The system releases the lock when
    /// the process dies, which marks the worktree as a leftover.
    lock: Option<File>,
}

impl Worktree {
    /// Worktree of a new fix: starts from a freshly fetched `origin/<base>`,
    /// pushes to `branch`.
    pub fn for_new_branch(
        repo_root: &Path,
        wshm_dir: &Path,
        base: &str,
        branch: &str,
    ) -> Result<Self> {
        Self::create(repo_root, wshm_dir, base, branch, &[])
    }

    /// Worktree of a branch that is already on the remote: starts from a
    /// freshly fetched `origin/<branch>`, pushes new commits on top of it.
    /// `base` is fetched too, for [`Self::merge`].
    pub fn for_existing_branch(
        repo_root: &Path,
        wshm_dir: &Path,
        branch: &str,
        base: &str,
    ) -> Result<Self> {
        Self::create(repo_root, wshm_dir, branch, branch, &[base])
    }

    fn create(
        repo_root: &Path,
        wshm_dir: &Path,
        start: &str,
        branch: &str,
        also: &[&str],
    ) -> Result<Self> {
        let repo_root = plain_path(repo_root.to_path_buf());
        let work = work_dir(wshm_dir)?;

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
            run(git(&repo_root)
                .args(["fetch", "--quiet", "origin"])
                .arg(format!("+refs/heads/{name}:{}", tracking(name))))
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
        info!("Fix worktree {} created from {start}", wt.path.display());
        Ok(wt)
    }

    /// Root of the worktree: working directory of the agent and of the tests.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A git command on this worktree. The git directory is given explicitly:
    /// the worktree's `.git` is a file that the agent can replace, and git
    /// would then run hooks and settings the agent wrote.
    pub fn git(&self) -> Command {
        let mut cmd = git(&self.path);
        cmd.env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.path);
        cmd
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
        let conflicts: Vec<String> =
            run(self
                .git()
                .args(["diff", "--name-only", "--diff-filter=U", "-z"]))?
            .split('\0')
            .filter(|f| !f.is_empty())
            .map(str::to_string)
            .collect();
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
            run(self.git().args(["commit", "--quiet", "-m", message]))
                .context("Failed to git commit")?;
        }
        run(self.git().args(["rev-parse", "--verify", "HEAD"]))
    }

    /// Push the current commit to the branch on origin (never forced).
    pub fn push(&self) -> Result<()> {
        run(self
            .git()
            .args(["push", "--quiet", "origin"])
            .arg(format!("HEAD:refs/heads/{}", self.branch)))
        .with_context(|| format!("Failed to push `{}`", self.branch))?;
        Ok(())
    }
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
                &["diff", "--cached"],
                &["diff"],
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
        Worktree::for_new_branch(&repos.main, &repos.wshm_dir(), "main", branch)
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
        wt.push().unwrap();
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
        wt.push().unwrap();
        drop(wt);
        assert_eq!(before, git_ok(&repos.main, &["rev-parse", "wshm/fix-1"]));
        repos.assert_no_worktree();
    }

    #[test]
    fn existing_branch_continues_from_the_remote_commit() {
        let repos = Repos::new();
        repos.push_elsewhere("wshm/fix-2", "fix.txt", "round one\n");
        let open = || {
            Worktree::for_existing_branch(&repos.main, &repos.wshm_dir(), "wshm/fix-2", "main")
                .unwrap()
        };

        let wt = open();
        assert_eq!(read(&wt, "fix.txt"), "round one\n");
        commit(&wt, "more.txt", "round two\n");
        wt.push().unwrap();
        drop(wt);
        assert_eq!(repos.origin_file("wshm/fix-2", "fix.txt"), "round one");
        assert_eq!(repos.origin_file("wshm/fix-2", "more.txt"), "round two");

        // Someone pushes during the round: refused, their commit is kept.
        let wt = open();
        repos.push_elsewhere("wshm/fix-2", "human.txt", "review\n");
        commit(&wt, "late.txt", "round three\n");
        assert!(wt.push().is_err());
        drop(wt);
        assert_eq!(repos.origin_file("wshm/fix-2", "human.txt"), "review");

        repos.assert_no_worktree();
        repos.assert_main_untouched();
    }

    #[test]
    fn a_missing_branch_is_an_error_and_leaves_nothing() {
        let repos = Repos::new();
        let err =
            Worktree::for_existing_branch(&repos.main, &repos.wshm_dir(), "wshm/fix-404", "main")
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
        live.push().unwrap();
        next.push().unwrap();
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
