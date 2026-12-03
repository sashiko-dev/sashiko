+++
title = "Agent Toolbox and Worktree Confinement Policy"
paths = [
    "src/toolbox/",
]
symbols = [
    "LlmTool",
    "ToolBox",
    "capped_output",
]
+++

## Worktree Sandboxing and Read-Only Confinement

- All agent tools exposed through `ToolBox` (`src/toolbox/`) are invoked with
  LLM-controlled arguments while reviewing untrusted patches and must remain
  strictly read-only and confined to the target git worktree (and the optional
  read-only prompts directory when explicitly configured).
- Reject any tool path argument containing `..` traversal components, leading
  `/` absolute paths, or symlink escapes outside the allowed root before reading
  from the filesystem.
- When a tool delegates to git (`git_blame`, `git_diff`, `git_log`, `git_show`,
  `git_grep`, `read_file` at virtual head), always spawn via `git_cmd` and pass
  `--end-of-options` or `--` before user/model-supplied paths or regexes so
  leading `-` arguments cannot inject git flags.
- Every tool must bound its captured stdout/stderr and returned payload size
  (`MAX_CAPTURED_STDOUT` / `capped_output`) and enforce `TOOL_COMMAND_TIMEOUT`
  so a runaway search or huge file cannot stall the review stage or blow out the
  LLM context window.
- Tool execution errors (such as missing files, invalid regexes, or non-existent
  revisions) must return structured error descriptions to the model rather than
  panicking or aborting the entire review workflow.

### Scoped exception: local_exec

`LocalExecTool` (registered only by `ToolBox::new_with_local_exec`) is the one
non-read-only tool. It runs an operator-allowlisted command in the checkout and
is not confined to read-only access. It is permitted only under all of:

- `[review] local_exec` is enabled, the review is a single-commit `sashiko
  review HEAD`, and the checkout is the operator's own (`current_tree`);
- an explicit exact-command allowlist is configured and none of the settings
  came from a file inside the checkout;
- the daemon never registers it.

It is an allowlist, not a sandbox: the reviewed tree's build scripts run as the
operator with a reduced environment, and whether the tree is trusted is the
operator's responsibility. It still bounds output and wall-clock time and runs
in its own process group, killed on timeout; see the generated code notes for
the current constants and helpers.
