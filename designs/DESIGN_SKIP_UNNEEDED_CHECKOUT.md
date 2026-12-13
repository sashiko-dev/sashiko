# Skipping Unnecessary Baseline Checkouts (and Warm Worktree Pool Follow-up)

## Proof That Review Tools Do Not Need a Checked-Out Worktree

When preparing a worktree for a patchset or commit range, full-tree
`git reset --hard <sha>` materializes ~80,000+ working-tree files for a Linux
checkout and requires deleting them on teardown. Every read-only review and
context tool queries the Git object database directly via explicit revision or
commit arguments rather than reading working-tree files:

| Component | Git / FS Mechanism | Reads Worktree Files? |
|---|---|---|
| `git_read_files` (`src/toolbox/git_read_files.rs`) | `git show <rev>:<path>` | No (object store) |
| `git_grep` (`src/toolbox/git_grep.rs`) | `git grep ... <rev> -- <paths>` | No (object store) |
| `git_blame` (`src/toolbox/git_blame.rs`) | `git blame <rev> -- <path>` | No (object store) |
| `git_diff` (`src/toolbox/git_diff.rs`) | `git diff <base> <target> -- <paths>` | No (object store) |
| `git_show` (`src/toolbox/git_show.rs`) | `git show <object> -- <paths>` | No (object store) |
| `git_find_files` (`src/toolbox/git_find_files.rs`) | `git ls-tree -r --name-only <rev>` | No (object store) |
| `git_ls` (`src/toolbox/git_ls.rs`) | `git ls-tree <rev>:<path>` | No (object store) |
| `git_log` (`src/toolbox/git_log.rs`) | `git log ... <range> -- <paths>` | No (object store) |
| Context prefetch (`src/worker/prefetch.rs`) | `git ls-tree`, `git cat-file`, `git grep <sha>` | No (object store) |
| Design tools (`src/toolbox/design_tools.rs`) | `git grep/show/log` on `<baseline_sha>` + `maintainer_notes_dir` | No (notes dir only) |
| `validate_path` (`src/toolbox/utils.rs`) | Walks missing path components up to existing worktree root | No (works with empty root) |
| `local_exec` (`src/toolbox/local_exec.rs`) | Runs allowlisted build commands in `worktree_path` | **Yes**, gated strictly on `current_tree && reviewing_head` (never created via `GitWorktree::new*`) |
| `git am` / `reset_hard` (`src/git_ops.rs`) | Materializes patches from mbox diffs onto disk | **Yes**, triggers `GitWorktree::ensure_checked_out()` lazily |

Because daemon reviews and non-`current_tree` local reviews never enable
`local_exec`, `GitWorktree::new_no_checkout` registers a lightweight detached
worktree (`git worktree add --detach --no-checkout`) without running
`git reset --hard`. If `git am` (`apply_patch`) or `reset_hard` is invoked for a
prerequisite or non-SHA email patch, `ensure_checked_out` populates the worktree
on demand. Otherwise (on SHA / cherry-pick / commit-range fast paths), zero
source files are written or deleted.

## Follow-up: Warm Worktree Pool (or Sparse Checkout) for `git am`

Patchsets arriving via NNTP/mbox without commit SHAs still need a checked-out
tree when `git am` runs. Maintaining a reusable warm worktree pool across
reviews was evaluated and deferred to a dedicated follow-up because:

1. **Cross-review contamination & failure recovery:** Failed `git am`, partial
   prerequisites, untracked files, or killed workers can leave `.git/index.lock`
   or `.git/rebase-apply/` state in a pooled worktree; recycling safely needs
   explicit lock cleanup, `git am --abort`, `git reset --hard`, and `git clean -fdx`.
2. **Worktree sharing & concurrency:** Daemon parent processes keep a worktree
   pinned across all patch worker subprocesses (`--reuse-worktree`), retries,
   and concurrent intra-series stages, requiring lease tracking and startup
   reclamation.
3. **Sparse-checkout alternative:** For `git am` series without custom merge
   drivers, configuring sparse checkout limited to the paths touched by the
   series + prerequisites avoids the 80k-file checkout completely with no
   cross-review mutable state, making it the preferred candidate to benchmark
   against a warm LRU worktree pool in a follow-up change.
