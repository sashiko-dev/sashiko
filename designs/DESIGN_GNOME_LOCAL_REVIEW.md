# Local static review for GNOME

Run `sashiko review --project gnome HEAD~3..HEAD` in the checkout to review
its last three commits. The checkout supplies the source and Git history.
GLib, GTK, Mutter, GNOME Shell and applications share one profile.

The patch determines which checks run. For example, a Meson change calls
for checking which targets an option affects. A change to an introspection
annotation calls for tracing ownership across the language boundary.

The reviewer uses the local review command's read-only tools. It cannot run
builds or tests. When the source leaves a question open, the report names
what to compare on the baseline and the reviewed revision. For example,
which actor has keyboard focus after the overview closes? Prefer an
existing test that GNOME CI can run on both revisions.

The profile works in one checkout. It requires no daemon or canonical GNOME
repository and does not post comments to GitLab.
