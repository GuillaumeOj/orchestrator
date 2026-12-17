//! Worktree service (FR-105, ADR-003): a sibling folder `<parent>/<repo>.worktrees/`
//! of the **main checkout**, relative paths, `git worktree lock` while in use,
//! and an idempotent creation = add + lock + DB row.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use orch_protocol::WorktreeKindSpec;
pub use orch_store::{WorktreeRow, WorktreeRowState};

pub use crate::git::git;
use crate::git::{git_ok, is_app_branch, real, valid_branch, valid_id};

/// Where worktree rows are kept: the core's store (the runtime's in-memory
/// mirror, or `orch_store::Store` directly). Creation writes the row before
/// and after the git steps, so a crash in between is finished by the reconciler.
pub trait WorktreeLedger {
    fn get_row(&self, path: &Path) -> Option<WorktreeRow>;
    fn put_row(&self, row: WorktreeRow) -> Result<()>;
    /// Rows of one project (by main checkout).
    fn rows_of(&self, repo: &Path) -> Vec<WorktreeRow>;
}

impl WorktreeLedger for orch_store::Store {
    fn get_row(&self, path: &Path) -> Option<WorktreeRow> {
        self.worktree(path).ok().flatten()
    }

    fn put_row(&self, row: WorktreeRow) -> Result<()> {
        self.write(move |tx| {
            orch_store::upsert_worktree_tx(tx, &row)?;
            Ok(())
        })
    }

    fn rows_of(&self, repo: &Path) -> Vec<WorktreeRow> {
        self.worktrees_of(repo).unwrap_or_default()
    }
}

/// `<parent>/<repo>.worktrees`.
pub fn worktree_root(repo: &Path) -> PathBuf {
    let repo = real(repo);
    let name = repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into());
    repo.parent().unwrap_or(Path::new("/")).join(format!("{name}.worktrees"))
}

/// Path and branch for a worktree kind (ADR-003 naming: no ref is both a file and a folder).
pub fn layout(repo: &Path, kind: &WorktreeKindSpec) -> Result<(PathBuf, String)> {
    let root = worktree_root(repo);
    let check = |s: &str| if valid_id(s) { Ok(()) } else { bail!("invalid name {s:?}") };
    Ok(match kind {
        WorktreeKindSpec::Solo { slug } => {
            check(slug)?;
            (root.join("solo").join(slug), format!("orch/solo/{slug}"))
        }
        WorktreeKindSpec::Integration { feature, branch } => {
            check(feature)?;
            if feature == "solo" {
                bail!("\"solo\" is reserved");
            }
            let branch = match branch {
                Some(b) if !valid_branch(b) => bail!("invalid branch {b:?}"),
                Some(b) => b.clone(),
                None => format!("orch/{feature}/integration"),
            };
            (root.join(feature).join("integration"), branch)
        }
        WorktreeKindSpec::Team { feature, role, n } => {
            check(feature)?;
            check(role)?;
            if feature == "solo" || role == "integration" {
                bail!("reserved name");
            }
            (root.join(feature).join(format!("{role}-{n}")), format!("orch/{feature}/{role}-{n}"))
        }
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GitWorktree {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub locked: bool,
    /// Git's `locked <reason>` (none when not locked or locked without a reason).
    pub lock_reason: Option<String>,
    pub prunable: bool,
    pub bare: bool,
}

/// `git worktree list --porcelain`.
pub fn list(repo: &Path) -> Result<Vec<GitWorktree>> {
    Ok(parse_porcelain(&git(repo, &["worktree", "list", "--porcelain"])?))
}

pub fn parse_porcelain(out: &str) -> Vec<GitWorktree> {
    let mut res: Vec<GitWorktree> = vec![];
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            res.push(GitWorktree { path: PathBuf::from(p), ..Default::default() });
            continue;
        }
        let Some(cur) = res.last_mut() else { continue };
        let (k, v) = line.split_once(' ').unwrap_or((line, ""));
        match k {
            "HEAD" => cur.head = Some(v.into()),
            "branch" => cur.branch = Some(v.trim_start_matches("refs/heads/").into()),
            "locked" => {
                cur.locked = true;
                cur.lock_reason = Some(v.trim().to_string()).filter(|r| !r.is_empty());
            }
            "prunable" => cur.prunable = true,
            "bare" => cur.bare = true,
            _ => {}
        }
    }
    res
}

/// `git rev-parse --git-common-dir`, absolute.
pub fn common_dir(path: &Path) -> Result<PathBuf> {
    let out = git(path, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    Ok(PathBuf::from(out.trim()))
}

/// The main checkout of the repository `path` belongs to: the folder that
/// holds the common git dir. A linked worktree (even one nested inside the
/// main checkout, like `<repo>/.claude/worktrees/x`) resolves to its main
/// checkout (FR-105, ADR-003). Falls back to `path`'s own top level when the
/// git dir is not a `.git` folder (bare repo, `--separate-git-dir`).
pub fn main_checkout(path: &Path) -> Result<PathBuf> {
    let common = real(&common_dir(path)?);
    match (common.file_name(), common.parent()) {
        (Some(n), Some(parent)) if n == ".git" => Ok(parent.to_path_buf()),
        _ => toplevel(path).map(|p| real(&p)),
    }
}

pub fn toplevel(path: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git(path, &["rev-parse", "--show-toplevel"])?.trim()))
}

/// The checked-out branch, `main` when HEAD is detached or unreadable.
pub fn default_branch(repo: &Path) -> String {
    current_branch(repo).unwrap_or_else(|_| "main".into())
}

/// The checked-out branch (an error when HEAD is detached).
pub fn current_branch(repo: &Path) -> Result<String> {
    Ok(git(repo, &["symbolic-ref", "--short", "HEAD"])?.trim().to_string())
}

pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    git_ok(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
}

/// `refs/remotes/origin/<branch>` exists (as last fetched).
pub fn remote_branch_exists(repo: &Path, branch: &str) -> bool {
    git_ok(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")])
}

/// The repository has an `origin` remote.
pub fn has_origin(repo: &Path) -> bool {
    git_ok(repo, &["remote", "get-url", "origin"])
}

/// Creates (or finishes creating) a worktree. Each step is idempotent:
/// 1. DB row `creating`; 2. `git worktree add` unless git already has it;
/// 3. `git worktree lock` unless locked; 4. row `ready`.
///
/// `repo` may be any checkout of the repository: the sibling folder goes next
/// to the main checkout, and the default base is `repo`'s current branch.
pub fn ensure(
    store: &dyn WorktreeLedger,
    repo: &Path,
    kind: &WorktreeKindSpec,
    base: Option<&str>,
    agent_id: Option<&str>,
) -> Result<WorktreeRow> {
    ensure_from(store, repo, kind, base, None, agent_id)
}

/// [`ensure`], a new branch cut from `start` (any rev, e.g. `origin/main`,
/// not tracked) instead of `base`; the row's `base` stays `base`. An
/// existing branch or worktree is used as it is.
pub fn ensure_from(
    store: &dyn WorktreeLedger,
    repo: &Path,
    kind: &WorktreeKindSpec,
    base: Option<&str>,
    start: Option<&str>,
    agent_id: Option<&str>,
) -> Result<WorktreeRow> {
    let given = real(repo);
    let base = match base {
        Some(b) => b.to_string(),
        None => default_branch(&given),
    };
    let repo = main_checkout(&given).unwrap_or(given);
    let (path, branch) = layout(&repo, kind)?;
    if let Some(row) = store.get_row(&path) {
        if row.state == WorktreeRowState::Ready && path.is_dir() {
            // The same path on another branch (a feature deleted without its
            // worktrees, launched again on a PR): never reused as this one.
            if row.branch != branch {
                bail!("{} is on {}, not {branch}: remove that worktree first", path.display(), row.branch);
            }
            lock(&repo, &path, row.agent_id.as_deref())?;
            return Ok(row);
        }
    }
    let row = WorktreeRow {
        path: path.clone(),
        repo: repo.clone(),
        branch,
        base,
        agent_id: agent_id.map(str::to_string),
        state: WorktreeRowState::Creating,
        created_at_ms: orch_protocol::now_ms(),
    };
    store.put_row(row.clone())?;
    complete_from(store, &row, start)
}

/// Steps 2–4 for a row in `creating` (also used by the reconciler).
pub fn complete(store: &dyn WorktreeLedger, row: &WorktreeRow) -> Result<WorktreeRow> {
    complete_from(store, row, None)
}

fn complete_from(store: &dyn WorktreeLedger, row: &WorktreeRow, start: Option<&str>) -> Result<WorktreeRow> {
    let repo = &row.repo;
    // Relative links survive a joint move of the repo and its sibling folder.
    git(repo, &["config", "worktree.useRelativePaths", "true"])?;
    let known = list(repo)?.into_iter().any(|w| real(&w.path) == real(&row.path));
    if !known {
        if let Some(parent) = row.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let p = row.path.display().to_string();
        let remote = format!("origin/{}", row.branch);
        if branch_exists(repo, &row.branch) {
            git(repo, &["worktree", "add", "-q", &p, &row.branch])?;
        } else if !is_app_branch(&row.branch) && remote_branch_exists(repo, &row.branch) {
            // Someone else's branch (a PR head): cut from its remote, never
            // from the base, also when the reconciler finishes the row.
            git(repo, &["worktree", "add", "-q", "--track", "-b", &row.branch, &p, &remote])?;
        } else if let Some(start) = start {
            if start.starts_with('-') {
                bail!("invalid start point {start:?}");
            }
            // Never tracking the start point: the branch is pushed under its own name.
            git(repo, &["worktree", "add", "-q", "--no-track", "-b", &row.branch, &p, start])?;
        } else {
            git(repo, &["worktree", "add", "-q", "-b", &row.branch, &p, &row.base])?;
        }
    }
    lock(repo, &row.path, row.agent_id.as_deref())?;
    let mut done = row.clone();
    done.state = WorktreeRowState::Ready;
    store.put_row(done.clone())?;
    Ok(done)
}

/// The reason [`lock`] gives, followed by the agent id.
const OWN_LOCK: &str = "orchestrator agent ";

impl GitWorktree {
    /// Locked by another tool (Claude Code, an IDE…), not by the app's own [`lock`].
    pub fn foreign_lock(&self) -> bool {
        self.locked && !self.lock_reason.as_deref().is_some_and(|r| r.starts_with(OWN_LOCK))
    }
}

/// `git worktree lock`; already locked is fine.
pub fn lock(repo: &Path, path: &Path, agent_id: Option<&str>) -> Result<()> {
    let locked = list(repo)?.into_iter().any(|w| real(&w.path) == real(path) && w.locked);
    if !locked {
        let reason = format!("{OWN_LOCK}{}", agent_id.unwrap_or("-"));
        git(repo, &["worktree", "lock", "--reason", &reason, &path.display().to_string()])?;
    }
    Ok(())
}

/// Every worktree of the repo except the main checkout and `except`.
pub fn others(repo: &Path, except: &Path) -> Vec<PathBuf> {
    let main = real(repo);
    let except = real(except);
    list(repo).unwrap_or_default().into_iter().map(|w| real(&w.path)).filter(|p| *p != main && *p != except).collect()
}

/// Half-done git operations and locks in one worktree (J10 steps 2.3–2.4).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Inspection {
    pub exists: bool,
    pub gitdir: Option<PathBuf>,
    /// `MERGE_HEAD`, `rebase-merge`, `rebase-apply`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`.
    pub in_progress: Vec<String>,
    pub index_lock: bool,
    pub unmerged: usize,
    pub dirty: usize,
    pub error: Option<String>,
}

/// `REBASE_HEAD` is not one: git leaves it behind a finished rebase (the
/// rebase dirs say whether one runs).
pub const IN_PROGRESS_MARKERS: &[&str] =
    &["MERGE_HEAD", "rebase-merge", "rebase-apply", "CHERRY_PICK_HEAD", "REVERT_HEAD"];

/// A rebase is in progress in the worktree whose gitdir is `gitdir`.
pub fn rebase_dir(gitdir: &Path) -> bool {
    gitdir.join("rebase-merge").exists() || gitdir.join("rebase-apply").exists()
}

pub fn inspect(path: &Path) -> Inspection {
    let mut i = Inspection { exists: path.is_dir(), ..Default::default() };
    if !i.exists {
        return i;
    }
    let gd = match git(path, &["rev-parse", "--absolute-git-dir"]) {
        Ok(s) => PathBuf::from(s.trim()),
        Err(e) => {
            i.error = Some(e.to_string());
            return i;
        }
    };
    // The `locked` marker file lives in the gitdir too: it is not "in progress".
    i.in_progress = IN_PROGRESS_MARKERS.iter().filter(|m| gd.join(m).exists()).map(|m| m.to_string()).collect();
    i.index_lock = gd.join("index.lock").exists();
    i.gitdir = Some(gd);
    if let Ok(u) = git(path, &["ls-files", "-u"]) {
        let mut paths: Vec<&str> = u.lines().filter_map(|l| l.split('\t').nth(1)).collect();
        paths.sort();
        paths.dedup();
        i.unmerged = paths.len();
    }
    if let Ok(s) = git(path, &["status", "--porcelain"]) {
        i.dirty = s.lines().count();
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{MemLedger, scratch_repo};

    #[test]
    fn naming() {
        let r = Path::new("/x/proj/demo");
        let (p, b) = layout(r, &WorktreeKindSpec::Solo { slug: "fix".into() }).unwrap();
        assert_eq!((p, b.as_str()), (PathBuf::from("/x/proj/demo.worktrees/solo/fix"), "orch/solo/fix"));
        let (p, b) = layout(r, &WorktreeKindSpec::Integration { feature: "checkout".into(), branch: None }).unwrap();
        assert_eq!(
            (p, b.as_str()),
            (PathBuf::from("/x/proj/demo.worktrees/checkout/integration"), "orch/checkout/integration")
        );
        let (p, b) =
            layout(r, &WorktreeKindSpec::Team { feature: "checkout".into(), role: "backend".into(), n: 2 }).unwrap();
        assert_eq!(
            (p, b.as_str()),
            (PathBuf::from("/x/proj/demo.worktrees/checkout/backend-2"), "orch/checkout/backend-2")
        );
        assert!(layout(r, &WorktreeKindSpec::Solo { slug: "../x".into() }).is_err());
        assert!(layout(r, &WorktreeKindSpec::Integration { feature: "solo".into(), branch: None }).is_err());
        let pr = |b: &str| WorktreeKindSpec::Integration { feature: "pr-42".into(), branch: Some(b.into()) };
        let (p, b) = layout(r, &pr("renovate/tokio-1.x")).unwrap();
        assert_eq!((p, b.as_str()), (PathBuf::from("/x/proj/demo.worktrees/pr-42/integration"), "renovate/tokio-1.x"));
        assert!(layout(r, &pr("-x")).is_err());
        assert!(layout(r, &pr("a..b")).is_err());
    }

    #[test]
    fn porcelain() {
        let w = parse_porcelain(
            "worktree /r\nHEAD abc\nbranch refs/heads/main\n\nworktree /r.worktrees/solo/x\nHEAD def\nbranch refs/heads/orch/solo/x\nlocked orch\n\nworktree /gone\nHEAD 1\ndetached\nprunable gitdir file points to non-existent location\n",
        );
        assert_eq!(w.len(), 3);
        assert_eq!(w[1].branch.as_deref(), Some("orch/solo/x"));
        assert!(w[1].locked && !w[0].locked);
        assert_eq!(w[1].lock_reason.as_deref(), Some("orch"));
        assert_eq!(w[0].lock_reason, None);
        assert!(w[2].prunable);
        let w = parse_porcelain("worktree /a\nlocked\n\nworktree /b\nlocked claude agent\n");
        assert!(w[0].locked && w[0].lock_reason.is_none());
        assert_eq!(w[1].lock_reason.as_deref(), Some("claude agent"));
    }

    #[test]
    fn create_is_idempotent_relative_and_locked() {
        let (_d, repo) = scratch_repo();
        let store = MemLedger::default();
        let kind = WorktreeKindSpec::Solo { slug: "fix".into() };
        let row = ensure(&store, &repo, &kind, None, Some("a1")).unwrap();
        assert_eq!(row.state, WorktreeRowState::Ready);
        assert_eq!(row.path, worktree_root(&repo).join("solo/fix"));
        assert_eq!(row.base, "main");
        let gitfile = std::fs::read_to_string(row.path.join(".git")).unwrap();
        assert!(gitfile.contains("gitdir: ../"), "relative link: {gitfile}");
        let wts = list(&repo).unwrap();
        let w = wts.iter().find(|w| real(&w.path) == row.path).unwrap();
        assert!(w.locked);
        assert_eq!(w.branch.as_deref(), Some("orch/solo/fix"));
        // Again: no error, same row.
        assert_eq!(ensure(&store, &repo, &kind, None, Some("a1")).unwrap().path, row.path);
        // A crash after `git worktree add` (row still `creating`, no lock) is finished.
        let k2 = WorktreeKindSpec::Solo { slug: "half".into() };
        let (p2, b2) = layout(&repo, &k2).unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", &b2, &p2.display().to_string(), "main"]).unwrap();
        let half = WorktreeRow {
            path: p2.clone(),
            repo: repo.clone(),
            branch: b2,
            base: "main".into(),
            agent_id: None,
            state: WorktreeRowState::Creating,
            created_at_ms: 0,
        };
        store.put_row(half.clone()).unwrap();
        let done = complete(&store, &half).unwrap();
        assert_eq!(done.state, WorktreeRowState::Ready);
        assert!(list(&repo).unwrap().iter().any(|w| real(&w.path) == p2 && w.locked));
        assert_eq!(others(&repo, &row.path), vec![p2]);
        assert_eq!(common_dir(&row.path).unwrap(), repo.join(".git"));
    }

    #[test]
    fn a_start_point_is_not_tracked_and_the_row_keeps_the_base() {
        let (_d, repo) = scratch_repo();
        let store = MemLedger::default();
        assert!(!has_origin(&repo));
        // `origin/main` one commit ahead of the local `main`.
        let main = git(&repo, &["rev-parse", "main"]).unwrap().trim().to_string();
        crate::fixtures::commit_file(&repo, "new.txt", "x", "ahead");
        let ahead = git(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        git(&repo, &["update-ref", "refs/remotes/origin/main", &ahead]).unwrap();
        git(&repo, &["reset", "-q", "--hard", &main]).unwrap();
        let kind = WorktreeKindSpec::Integration { feature: "f".into(), branch: None };
        let row = ensure_from(&store, &repo, &kind, Some("main"), Some("origin/main"), None).unwrap();
        assert_eq!(row.base, "main", "the row keeps the branch name");
        assert_eq!(git(&row.path, &["rev-parse", "HEAD"]).unwrap().trim(), ahead);
        let up = git(&repo, &["config", "--get", "branch.orch/f/integration.merge"]);
        assert!(up.as_ref().map_or(true, |s| s.trim().is_empty()), "not tracking: {up:?}");
        // An existing branch is never moved by a start point.
        let again = ensure_from(&store, &repo, &kind, Some("main"), Some("main"), None).unwrap();
        assert_eq!(git(&again.path, &["rev-parse", "HEAD"]).unwrap().trim(), ahead);
    }

    #[test]
    fn a_linked_worktree_project_places_worktrees_next_to_the_main_checkout() {
        let (_d, repo) = scratch_repo();
        // A project registered at a linked worktree nested in the main checkout,
        // as Claude Code's own `.claude/worktrees/<name>` are.
        let nested = repo.join(".claude/worktrees/feat");
        git(&repo, &["worktree", "add", "-q", "-b", "feat", &nested.display().to_string(), "main"]).unwrap();
        let nested = real(&nested);
        assert_eq!(main_checkout(&nested).unwrap(), repo);
        assert_eq!(main_checkout(&repo).unwrap(), repo);
        let store = MemLedger::default();
        let row = ensure(&store, &nested, &WorktreeKindSpec::Solo { slug: "x".into() }, None, Some("a1")).unwrap();
        assert_eq!(row.path, worktree_root(&repo).join("solo/x"));
        assert!(!row.path.starts_with(&repo), "outside the main checkout: {}", row.path.display());
        assert_eq!(row.repo, repo);
        assert_eq!(row.base, "feat", "the registered checkout's branch is the default base");
        // Seen from the main checkout, the project's own worktree is just another one.
        assert!(others(&row.repo, &row.path).contains(&nested));
        assert!(!others(&row.repo, &row.path).contains(&repo));
    }

    #[test]
    fn inspection_finds_merges_and_index_lock() {
        let (_d, repo) = scratch_repo();
        let store = MemLedger::default();
        let row = ensure(&store, &repo, &WorktreeKindSpec::Solo { slug: "m".into() }, None, None).unwrap();
        let i = inspect(&row.path);
        assert!(i.exists && i.in_progress.is_empty() && !i.index_lock, "{i:?}");
        let gd = i.gitdir.unwrap();
        std::fs::write(gd.join("MERGE_HEAD"), "0000\n").unwrap();
        std::fs::write(gd.join("index.lock"), "").unwrap();
        std::fs::write(row.path.join("new.txt"), "x").unwrap();
        let i = inspect(&row.path);
        assert_eq!(i.in_progress, ["MERGE_HEAD"]);
        assert!(i.index_lock);
        assert_eq!(i.dirty, 1);
        assert!(!inspect(Path::new("/nonexistent/wt")).exists);
    }
}
