//! `gitree sync` — one-shot post-merge housekeeping for fork workflows.
//!
//! Removes worktrees whose PR branches were merged, fast-forwards the
//! default branch from its configured upstream, pushes it to the fork,
//! merges the updated branch into every other worktree, and deletes
//! stale branches.

use crate::clean::{self, CleanOptions};
use crate::error::{GitreeError, Result};
use crate::git::WorktreeEntry;
use crate::pull::{self, PullOptions};
use crate::repo::Wrapper;
use crate::switch::shell_escape;

/// Options for `gitree sync`.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// Worktrees to remove (branches whose PRs were merged).
    pub branches: Vec<String>,
    /// Override the branch to sync (default: main, fallback master).
    pub branch: Option<String>,
}

/// Runs the `sync` command.
///
/// The sequence is idempotent: every step is a no-op when its work is
/// already done, so a failed run can simply be repeated after fixing the
/// cause (a merge conflict, or a refused push).
///
/// The push step runs plain `git push` and lets git's own configuration
/// pick the fork (`remote.pushdefault`/`push.default`) — gitree never
/// forces a push and never invents a remote.
///
/// # Errors
///
/// Returns an error if git fails, the default branch's worktree is dirty
/// or diverged from its upstream, a push is refused, or a merge conflicts
/// (resolve it in the worktree and re-run).
pub fn run(wrapper: &Wrapper, opts: SyncOptions) -> Result<()> {
    let git = wrapper.git();
    let main_branch = pull::resolve_target_branch(&git, opts.branch.as_deref())?;

    remove_merged(wrapper, &opts.branches, main_branch.as_str())?;

    pull::run(
        wrapper,
        PullOptions {
            all: false,
            branch: opts.branch,
            autostash: false,
        },
    )?;

    let worktrees = git.worktree_list()?;
    let main_wt = worktrees
        .iter()
        .find(|wt| wt.branch.as_deref() == Some(main_branch.as_str()));
    let Some(main_wt) = main_wt else {
        return Err(GitreeError::Other(format!(
            "no worktree for '{}' — run `gitree add {}` first",
            main_branch.as_str(),
            shell_escape(main_branch.as_str())
        )));
    };

    eprintln!("Pushing '{}' …", main_branch.as_str());
    if let Err(e) = wrapper.git_for(main_wt.path.as_path()).push() {
        return Err(GitreeError::Other(format!(
            "push failed ({e}) — the push target comes from git's own \
             configuration; set `remote.pushdefault` to your fork"
        )));
    }

    merge_into_others(wrapper, &worktrees, main_branch.as_str())?;

    eprintln!("Removing stale branches …");
    clean::run(wrapper, CleanOptions { force: true })?;

    eprintln!("Done.");
    Ok(())
}

/// Removes the worktrees for merged branches, tolerating already-removed
/// ones so a re-run of an interrupted sync does not abort.
///
/// The local branch is left for the final clean step: a squash-merged
/// branch is not ancestry-merged, so only the force delete can remove it.
fn remove_merged(wrapper: &Wrapper, branches: &[String], main_branch: &str) -> Result<()> {
    if branches.is_empty() {
        return Ok(());
    }
    let git = wrapper.git();
    for branch in branches {
        match wrapper.resolve_worktree(branch) {
            Ok(entry) => {
                if entry.branch.as_deref() == Some(main_branch) {
                    return Err(GitreeError::Other(format!(
                        "refusing to remove the '{main_branch}' worktree during sync"
                    )));
                }
                eprintln!("Removing worktree: {}", entry.path.display());
                git.worktree_remove(entry.path.as_path(), false)?;
            }
            Err(GitreeError::WorktreeNotFound(_)) => {
                eprintln!("No worktree for '{branch}' — already removed.");
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Merges the updated default branch into every other worktree.
///
/// Worktrees that are dirty, diverged from their branch, or detached are
/// skipped with a note. The first conflict aborts the run: the worktree
/// keeps its conflict markers, the remaining steps are simply re-run by
/// invoking sync again.
fn merge_into_others(
    wrapper: &Wrapper,
    worktrees: &[WorktreeEntry],
    main_branch: &str,
) -> Result<()> {
    let source = format!("refs/heads/{main_branch}");
    for wt in worktrees
        .iter()
        .filter(|wt| !wt.bare && wt.branch.is_some())
    {
        let branch = wt.branch.as_deref().unwrap_or_default();
        if branch == main_branch {
            continue;
        }
        let wt_git = wrapper.git_for(wt.path.as_path());

        // Revalidate the worktree identity immediately before mutating:
        // the snapshot may be stale if the user switched branches meanwhile.
        match wt_git.current_branch()? {
            Some(current) if current == branch => {}
            Some(other) => {
                eprintln!("Skipped '{branch}' — the worktree now has '{other}' checked out.");
                continue;
            }
            None => {
                eprintln!("Skipped '{branch}' — the worktree has a detached HEAD now.");
                continue;
            }
        }

        let dirty = wt_git.dirty_count()?;
        if dirty > 0 {
            eprintln!("Skipped '{branch}' — dirty worktree ({dirty} change(s)).");
            continue;
        }

        eprintln!("Merging '{main_branch}' into '{branch}' …");
        wt_git.merge_no_edit(branch, &source)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_options_construction() {
        let opts = SyncOptions {
            branches: vec!["feature/x".into()],
            branch: None,
        };
        assert_eq!(opts.branches, vec!["feature/x"]);
        assert!(opts.branch.is_none());
    }

    #[test]
    fn remove_merged_is_noop_without_branches() {
        // Without worktree arguments the step must not touch git at all.
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("proj");
        std::fs::create_dir_all(root.join(".bare")).unwrap();
        std::fs::write(root.join(".git"), "gitdir: ./.bare\n").unwrap();
        let wrapper = crate::repo::Wrapper::from_cwd(&root).unwrap();
        remove_merged(&wrapper, &[], "main").unwrap();
    }
}
