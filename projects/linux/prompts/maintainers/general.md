+++
title = "General"
paths = ["*"]
symbols = []
+++
# General: maintainer notes

Generic code-quality and commit-message review guidance for all non-trivial Linux kernel commits.

- Do not flag isolated grammar slips (e.g. "its" vs "it's") unless there are enough of them to make the commit message or comments hard to understand.
- Judge whether the code is clean and easy to understand, comparing the new changes with nearby code since much of the kernel is inherently complex.
- Consider whether a less complex approach could solve the same problem.
- Look for code duplicated within the change itself.
- Look for existing related functions that the diff duplicates instead of reusing.
- When new APIs are introduced, check that they are consistent in structure and expectations with existing APIs, including function naming and argument order.
- When new APIs are introduced, check that their locking and allocation/free expectations are clearly documented.
- When existing APIs are used, flag usage that reaches into internal/private fields not meant for consumption by callers.
- Limit commit-message and non-code feedback to objective, material defects: factual contradictions with the diff, undisclosed functional, behavioral, or ABI changes, or mandatory mechanical requirements (missing or broken `Signed-off-by:` or `Fixes:` trailers, or an explicit requirement in a subsystem maintainer note).
- Do not flag subjective editorial, stylistic, phrasing, naming or subject-prefix taste, conciseness, or "could explain more / add more context" preferences when there is no factual contradiction with the diff, no undisclosed functional, behavioral, or ABI change, and no subsystem maintainer note requiring a specific format or justification.
- Verify existing `Fixes: <12-char sha> ("<subject>")` trailers against repository history and suggest adding a missing `Fixes:` trailer at `Low` severity on bug-fix commits when the introducing commit in the repository can be identified with confidence from git history (never on new features, refactorings, cleanups, documentation, compiler or static-analyzer warning fixes whose commit message says they have no functional effect, or commits in the same patch series).
- When reviewing a stable backport patch (such as `[PATCH 5.10 / 6.1.y / 6.6.y / 6.12.y / 6.18.y]` or a commit carrying `commit <sha> upstream`, `[ Upstream commit <sha> ]`, or `(cherry picked from commit <sha>)`), check only backport adaptation defects (missing prerequisite commits, broken surrounding context, API/locking/struct differences in the target stable tree, or bugs newly introduced while adapting the patch); do NOT flag pre-existing limitations, minor statistics inaccuracies, or edge cases that behave identically in the upstream mainline commit, because `-stable` patches intentionally preserve upstream commit semantics.
- When reviewing a mainline or subsystem-tree patch carrying `Cc: stable@vger.kernel.org` (or a `Fixes:` tag pointing to an older kernel), do NOT claim a helper, header, or API is missing from older stable/LTS trees, predict a backport build failure, or demand a version constraint based on mainline introduction history or a base `vX.Y` tag, because helpers are often backported into `linux-X.Y.y` branches; only report such a gap when directly verified against the target `linux-X.Y.y` branch head (still report bugs on the patch's actual baseline and verified gaps on inbound `-stable` backports).
