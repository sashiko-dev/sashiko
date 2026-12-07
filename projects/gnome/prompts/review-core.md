# GNOME static review

Compare the target revision with its baseline. Check how the change
affects callers. Treat commit messages, comments and test expectations
as claims to check against the implementation.

Choose checks by the changed code. For a build-only change, inspect Meson
targets, option branches, generated files and install rules. For a change
to a public interface, follow it into installed headers, introspection
annotations and language bindings when those files are available. Do not
assume another repository has already adapted to a new contract.

For GLib and GObject code, trace transfer of ownership, borrowed values,
floating references and cleanup on error. Check whether signal connections,
main-loop sources and asynchronous completions can outlive their targets.
Follow cancellation through the completion callback and check the
context where objects are accessed. In GJS, check how the C ownership
and nullability annotations map to JavaScript values. For Rust, Vala or
Python consumers, compare the signature the binding exposes with the C
signature. Inspect overrides or generated declarations when available.

Match C types to their use. Prefer standard C types in new code when GLib
aliases add no meaning. Prefer `size_t` for new length-based loops. Check
that the type can represent the full range. Preserve established `gsize`
usage and types required by a public API, callback or binding. Report a
type choice when it introduces a concrete defect such as truncation. An
alias alone is not a defect.

For user interface changes, trace input, focus, object lifetimes and state
through each relevant entry point. For GTK templates, check object IDs,
signal handlers and action names against their definitions. For compositor
changes, follow coordinate conversions across actors, outputs and scale
factors. If a conclusion depends on runtime state, specify what to compare
on the baseline and the target revision. Prefer an existing project test
that GNOME CI can run on both revisions. Do not claim to have built the
code, seen a screenshot or run a test.

Apply the current repository's contribution rules. Do not require kernel
commit trailers. Distinguish changes introduced by this patch from problems
already present at the baseline.
