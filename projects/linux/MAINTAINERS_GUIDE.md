# Sashiko: Guide for Kernel Maintainers

Welcome to the Sashiko guide for Linux Kernel Maintainers. This document outlines how you can interact with Sashiko and configure its behavior for your mailing lists.

## Support & Contact

If you have questions, feedback, or need assistance, please reach out through the following channels:

*   **GitHub Issues:** Use our issue tracker for bug reports, unexpected AI behavior, and feature requests.
*   **GitHub Pull Requests:** For contributing code, adjusting tracking configurations, or improving prompt templates.
*   **Mailing List:** Contact the Sashiko development mailing list at `sashiko@lists.linux.dev` for general discussions and inquiries. Automated patch reviews and bot communications use `sashiko-reviews@lists.linux.dev`.

## Tracking a New Mailing List

To request tracking for a new lore or NNTP mailing list, you can either:

1.  **Submit a Pull Request:** Add a `["<list-email>"]` section to [`projects/linux/mailing_lists.toml`](mailing_lists.toml). Sashiko automatically derives the Lore NNTP group name by reversing the domain components and appending the list's local part (e.g., `bpf@vger.kernel.org` becomes `org.kernel.vger.bpf`). If the NNTP group name on `nntp.lore.kernel.org` does not follow this convention, set `nntp_group = "..."` explicitly in the section.
2.  **Send an Email:** Contact the Sashiko development mailing list (`sashiko@lists.linux.dev`) and `Cc: Roman Gushchin <roman.gushchin@linux.dev>` with your request.

## Bug and Embargo Access (`bugs_access.toml`)

Sashiko shows bugs, embargoed review results, and review transcripts to the
maintainers (`M:` and `R:`) of the `MAINTAINERS` sections that cover the changed
files. When `MAINTAINERS` alone does not match how your subsystem works, send a
pull request updating [`projects/linux/bugs_access.toml`](bugs_access.toml) to
extend or override access without changing `MAINTAINERS` or `get_maintainer.pl`
patch recipients:

*   **Subsystem developer groups (`read` and `read_write`):** Grant developers
    who are not listed in `MAINTAINERS` read-only (`read = [...]`) or full
    maintainer (`read_write = [...]`) access to your section's **Bugs** tab and
    embargoed reviews:
    ```toml
    [[grant]]
    section = "BTRFS FILE SYSTEM"
    read = ["dev1@example.org", "Developer Two <dev2@example.org>"]
    read_write = ["co-maintainer@example.org"]
    ```
*   **Upstream pull-request receivers (`paths`):** If you receive pull requests
    for a subtree that `MAINTAINERS` does not list under your section (such as
    the SoC group for platform device trees and SoC drivers), grant your
    section's `M:` and `R:` maintainers access to those paths (optionally with
    `access = "read"` for read-only visibility):
    ```toml
    [[grant]]
    section = "ARM AND ARM64 SoC SUB-ARCHITECTURES (COMMON PARTS)"
    paths = ["arch/*/boot/dts/", "drivers/soc/", "drivers/firmware/"]
    ```
*   **Custom sub-sections and overrides:** Define standalone path-scoped grants
    (`paths` + `read` / `read_write`) or override inherited `MAINTAINERS` emails
    and paths (`exclude_emails`, `replace_emails`, `exclude_paths`,
    `replace_paths`).

See [docs/configuration.md](../../docs/configuration.md#projectsprojectbugs_accesstoml)
for the complete schema.

## Adding and Updating Maintainer Notes

Sashiko separates objective codebase facts from human maintainer guidance:

*   **Automatic Code Notes (`projects/linux/prompts/notes/`):** Extracted and verified directly from the kernel source tree by `sashiko notes`. You do not need to write prompts explaining what functions return, which locks protect a struct field, or how refcounts work.
*   **Maintainer Notes (`projects/linux/prompts/maintainers/*.md`):** Short, human-written markdown files recording what you and your community expect beyond what is visible in the C/Rust code—coding preferences, deprecated vs. preferred APIs, patch and tree policies, and what classes of noise to ignore.

During every review, Sashiko deterministically loads all maintainer notes whose `paths` or `symbols` match the patch under review and injects them as authoritative `<maintainer_notes>` policy.

### File Format & Front Matter

Each maintainer note lives at [`projects/linux/prompts/maintainers/<subsystem>.md`](prompts/maintainers/) and begins with a `+++`-delimited TOML front matter block followed by a markdown body of bullet points:

```markdown
+++
title = "Networking Drivers"
paths = ["drivers/net/"]
symbols = ["ethtool_ops", "netdev_*"]
+++
# Networking Drivers: maintainer notes

- Prefer standard device statistics over custom ethtool counters when a standard counter exists.
- Do not suggest devm_* helpers for net_device allocation or registration lifecycles.
```

The front matter supports three keys (no unknown keys are permitted):

*   **`title`** *(required)*: Human-readable subsystem or topic name (rendered in `<maintainer_note subsystem="...">`).
*   **`paths`** *(optional if `symbols` is non-empty)*: `MAINTAINERS`-style file patterns matched against every file touched by the patch:
    *   Directory prefix ending in `/` (e.g., `"drivers/net/"`, `"fs/nfsd/"`) matches any file under that directory tree.
    *   Exact file path or glob (e.g., `"*.rs"`, `"include/linux/bpf*.h"`, `"drivers/pci/quirks.c"`).
    *   `"*"` matches every patch (reserved for [`general.md`](prompts/maintainers/general.md); subsystem notes must scope `paths` to their own files).
*   **`symbols`** *(optional if `paths` is non-empty)*: C/Rust identifiers or `<prefix>*` wildcards (e.g., `"ethtool_ops"`, `"netdev_*"`, `"bpf_*"`) matched against identifiers on added/removed diff lines and `@@` hunk headers. Avoid short or ubiquitous C tokens (such as `"dev*"`, `"err"`, or `"lock*"`) that would match unrelated patches across the kernel.

At least one of `paths` or `symbols` must be non-empty, and the markdown body after the closing `+++` must not be empty.

### Guidelines for Writing Effective Notes

*   **Focus on policies and preferences, not code facts:** State review rules that cannot be derived from reading the source code (preferred helpers, subsystem conventions, tree/UAPI policies, or recurring nitpicks to suppress). Facts about how the code works belong in source comments or automatic code notes.
*   **Scope "do not report" rules narrowly:** Because Sashiko treats `<maintainer_notes>` as binding policy, an overly broad ignore rule can hide real bugs. Always state the exact boundary of what to ignore versus what to still report—for example, in [`rust.md`](prompts/maintainers/rust.md):
    > - Do not flag ordinary build failures or Clippy style lints in the default config; CI already checks those.
    > - Do report conditional-compilation problems (including broken rustdoc intra-doc links to `CONFIG_*`-gated types) as bugs.
*   **One rule per bullet:** Keep bullets direct, concrete, and self-contained.

### Validating & Submitting Your Note

1.  Add or edit `projects/linux/prompts/maintainers/<subsystem>.md` (`build.rs` discovers and bundles all `maintainers/*.md` files automatically).
2.  Verify that all maintainer notes parse cleanly:
    ```bash
    cargo test test_shipped_maintainer_notes_parse
    ```
3.  Submit a GitHub Pull Request, or email your proposed bullets to `sashiko@lists.linux.dev` (`Cc: Roman Gushchin <roman.gushchin@linux.dev>`).

## How Sashiko Detects the Baseline for Your Patch

Before reviewing, Sashiko must determine which kernel tree and commit your patch is based on (the "baseline"). It builds an ordered list of candidate baselines and uses the first one the series applies cleanly against:

1.  **Explicit base commit** — the `base-commit:` trailer in the patch body.
2.  **Version tag** — e.g. `[PATCH 5.15.y]` maps to the `linux-5.15.y` stable branch or the local `v5.15` tag.
3.  **Subsystem tree** — the subsystem matched from `MAINTAINERS` (via its `F:` path patterns), using that entry's `T:` trees.
4.  **linux-next** — the aggregate `linux/linux-next` tree.
5.  **Mainline** — Linus/origin `master`.
6.  **Custom remotes** — trees you configure under `[git.custom_remotes]`.

### How `{subsystem}-next` trees are chosen

A subsystem's `T:` entries in `MAINTAINERS` point to the tree(s) Sashiko uses as baselines. Many subsystems maintain a `-next` tree (e.g. `net-next`, `perf-tools-next`) that carries in-flight work. Sashiko prefers the `-next` variant when the patch subject carries a `-next` prefix (e.g. `[PATCH net-next] ...`), since that signals the patch targets the `-next` branch.

If the subject does not carry `-next` and the subsystem lists both a stable and a `-next` tree, the stable tree is preferred. When the `-next` tree is the *only* `T:` entry for the subsystem, it is used regardless of the subject.

You can add additional baseline trees (and restrict to specific branches) with `[[git.custom_remotes]]` in your Sashiko config; see [`docs/configuration.md`](../../docs/configuration.md) for the schema.

## Configuring Mailing List & Email Delivery Options

All per-mailing-list ingestion, embargo, email delivery, and Patchwork settings for Linux live in [`projects/linux/mailing_lists.toml`](mailing_lists.toml). Each section key is the mailing list's email address (e.g. `["bpf@vger.kernel.org"]`), and omitted fields inherit from `[defaults]`:

*   **`track`:** Whether Sashiko ingests patches from this list via NNTP (default: `true`). Set `track = false` to configure delivery rules for an external list without polling NNTP for it.
*   **`nntp_group`:** Optional explicit Lore NNTP group override when the group name cannot be derived from the email address (e.g., `devicetree@vger.kernel.org` -> `org.kernel.vger.linux-devicetree`).
*   **`reply_to`:** List of recipient groups to include on review emails (`"author"`, `"list"`, `"recipients"`). Defaults to `[]` (tracked for the Web UI only, with no outbound emails sent unless `reply_to` or `cc` is configured). Set `reply_to = ["author"]` to send reviews only to the patch author without pinging the public list, or `reply_to = ["author", "list", "recipients"]` to reply to the public list and CC'd individuals.
*   **`positive_review`:** Who receives a review email when 0 issues are found: `"none"` (default), `"author"` (send positive confirmation only to the patch author), or `"all"` (use the normal `reply_to` and `cc` recipients).
*   **`mute_all`:** Completely mutes Sashiko for the mailing list, preventing any review emails from being sent.
*   **`cc`:** Static email addresses that should always receive a copy of the review.
*   **`ignored_emails`:** Author email addresses whose submissions will be muted.
*   **`embargo_hours`:** Hours to wait before publishing a review with findings (default: `0`). Clean reviews are released immediately after the complete patchset review succeeds.
*   **`respin_pacing_hours`:** Minimum hours between rapid follow-up revisions of a mailing-list series when no maintainer (`M:`/`R:`) replied or released the prior embargo early (default: `24`, `0` disables pacing). Maintainer-authored patches are exempt, clean reviews still release immediately, and `subject_prefixes` / lowest-explicit-value precedence works the same way as `embargo_hours`.
*   **`subject_prefixes`:** Optional subject prefix tags (e.g. `["net", "net-next"]`) used to disambiguate `embargo_hours` and `respin_pacing_hours` when a patch is cross-posted to multiple mailing lists.
*   **`report_preexisting_bugs`:** Controls whether reviews of the first non-RFC posting of a series mention closely related, non-security-sensitive pre-existing bugs (`true` by default, using a `"high"` minimum severity; at most one bug on small patches and two on larger patches, and each bug is mentioned at most once across all reviews). Set `report_preexisting_bugs = false` (or `"none"`) to disable related pre-existing bug mentions for your list (for cross-posted series, any matched list with `false` disables them), or set `"low"`, `"medium"`, `"high"`, or `"critical"` to adjust the minimum severity floor (the strictest matched floor wins).

**Web UI tracking only (default):** Adding an empty section `["amd-gfx@lists.freedesktop.org"]` tracks and reviews patches from the list for the Web UI without sending outbound emails (`reply_to = []`):

```toml
["amd-gfx@lists.freedesktop.org"]
```

**Author-only delivery:** Set `reply_to = ["author"]` to send reviews with findings directly to the patch author without pinging the public mailing list:

```toml
["intel-xe@lists.freedesktop.org"]
reply_to = ["author"]
```

**Public list delivery:**

```toml
["bpf@vger.kernel.org"]
embargo_hours = 0
subject_prefixes = ["bpf", "bpf-next"]
reply_to = ["author", "list", "recipients"]
```

**Disabling related pre-existing bug mentions:**

```toml
["linux-mm@kvack.org"]
reply_to = ["author", "list", "recipients"]
embargo_hours = 24
report_preexisting_bugs = false
```

**Configuration:** To request a change to your mailing list configuration in [`projects/linux/mailing_lists.toml`](mailing_lists.toml), please open a GitHub Pull Request or Issue, or email the development mailing list (`sashiko@lists.linux.dev`).
