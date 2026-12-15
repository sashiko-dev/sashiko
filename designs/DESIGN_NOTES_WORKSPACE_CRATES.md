# Design: Compressed Workspace Data Crates for Code Notes

## Problem

`sashiko-0.9.6.crate` reached `10,504,074` bytes — exceeding crates.io's
10 MiB (`10,485,760` byte) package limit and blocking `cargo publish`.

Inspecting the `.crate` archive shows the size is overwhelmingly driven
by generated Linux code-notes snapshots embedded directly from the root
package:

- `projects/linux/prompts/notes/6.18/` (484 files): ~3.69 MB gzipped / 10.85 MB raw
- `projects/linux/prompts/notes/7.3/` (483 files): ~3.56 MB gzipped / 10.37 MB raw
- `src/`: ~2.10 MB gzipped / 9.80 MB raw
- `static/`: ~0.89 MB gzipped (`static/logo_large.png` alone is 742 KB and unreferenced)
- All remaining prompts, maintainer notes, docs, and scripts combined: ~0.76 MB gzipped

In addition, root `build.rs` currently emits one uncompressed
`include_bytes!(...)` entry per file, inflating the compiled `sashiko`
binary by ~22 MB of uncompressed markdown/JSON even though
`prompt_bundle::install_prompt_bundle()` unpacks all files to disk once
per bundle revision under `$XDG_DATA_HOME/sashiko/prompts/`.

## Goals

- Keep `cargo install sashiko` a 100% self-contained, single-binary,
  offline-ready installation with zero runtime network fetches for
  prompts or code notes.
- Keep every published crate comfortably under crates.io's 10 MiB cap
  (target < 4 MiB each) as future Linux snapshots and other projects
  (QEMU, LLVM, Zephyr, binutils-gdb, GCC) add code notes.
- Preserve existing repository file paths
  (`projects/<project>/prompts/notes/<set>/`) so `sashiko notes`,
  docs, Docker builds, and review prompts require zero path migration.
- Shrink the compiled `sashiko` binary by storing each notes snapshot as
  a single deterministic gzip-compressed blob rather than ~1,000 raw
  `include_bytes!` blobs.
- Avoid re-publishing unchanged historical notes snapshots on every
  Sashiko release.

## Non-Goals

- Changing how `src/notes/select.rs` or `src/notes/output.rs` reads or
  writes `manifest.json` and `units/*.md`.
- Moving hand-written prompts or `severity.md` guides out of the root
  crate (they total ~100 KB and several `*_severity_guide()` helpers
  return `&'static str` directly).

## Design

### 1. In-Place Workspace Layout

Convert the repository root `Cargo.toml` into a non-virtual Cargo
workspace (`members = [".", "crates/sashiko-notes-pack", "projects/linux/prompts/notes/6.18", "projects/linux/prompts/notes/7.3"]`).

Because the root package stays the default workspace member, existing
developer and CI commands (`cargo build --release`, `cargo test --all-features`,
`cargo clippy --all-targets --no-default-features`,
`cargo clippy --all-targets --no-default-features --features cache`,
`Dockerfile`, and `scripts/package-release.sh`) continue operating on
the `sashiko` root package unchanged.

Keeping each notes crate in place inside
`projects/linux/prompts/notes/<set>/` has two major advantages:
1. No files are moved in git; `sashiko notes` continues writing
   `manifest.json` and `units/<slug>.md` to the exact same path.
2. Cargo automatically treats any nested directory containing a
   `Cargo.toml` as a separate sub-package and excludes it from the
   parent `sashiko` `.crate` tarball.

### 2. Shared Helper Crate: `crates/sashiko-notes-pack`

A small, pure-Rust crate depending only on `flate2` (already in
`Cargo.lock` with its default `miniz_oxide` backend; zero C
dependencies) owns the archive format, path validation, and
fingerprinting in one place:

- **Wire format (inside a single deterministic gzip stream, `mtime = 0`):**
  - 8-byte magic header: `b"SHKNOTE1"`
  - `u32` big-endian entry count
  - Repeated entries (sorted lexicographically by relative path):
    - `u32` big-endian path byte length + UTF-8 relative path (`<prefix>/...`)
    - `u32` big-endian content byte length + raw content bytes
- **Build-time emitter (`emit_notes_bundle(prefix: &str)`):**
  - Called from each data crate's 3-line `build.rs`.
  - Emits `cargo:rerun-if-changed=manifest.json` and
    `cargo:rerun-if-changed=units`.
  - Collects `manifest.json` and files under `units/` (recursively),
    skipping `.git` and `*.facts.json` sidecar files.
  - Sorts entries deterministically by full bundle path
    (`<prefix>/<relative>`), computes the 64-bit `content_fingerprint`
    over `(full_path, bytes)`, packs and compresses them into
    `$OUT_DIR/bundle.bin.gz`, and writes `$OUT_DIR/notes_bundle.rs`
    exposing:
    - `pub const PREFIX: &str`
    - `pub const FINGERPRINT: u64`
    - `pub const BUNDLE_GZ: &[u8]`
  - Only rewrites generated files when their bytes change so unchanged
    crates do not trigger spurious rebuilds.
- **Runtime decoder (`unpack_notes_bundle(bundle_gz: &[u8])`):**
  - Verifies the magic header and bounds both entry count (max `50_000`)
    and total decompressed size (max `128 MiB`) to prevent OOM on
    corrupt input.
  - Validates every relative path strictly (non-empty, no backslashes or
    NUL bytes, every `std::path::Path` component must be
    `Component::Normal`, preventing path traversal).
  - Verifies trailing garbage / truncation errors cleanly via `Result`.

### 3. In-Place Linux Notes Data Crates

Each large notes snapshot directory gets 3 small files:
- `projects/linux/prompts/notes/6.18/` -> crate `sashiko-linux-notes-6-18` (`version = "0.1.0"`, prefix `"kernel/notes/6.18"`)
- `projects/linux/prompts/notes/7.3/` -> crate `sashiko-linux-notes-7-3` (`version = "0.1.0"`, prefix `"kernel/notes/7.3"`)

Each crate's `Cargo.toml` sets `exclude = ["**/*.facts.json"]` so
audit sidecars are never packaged into crates.io tarballs, and declares
`sashiko-notes-pack` as a `[build-dependencies]` entry with both
`version` and `path`.

Versioning each notes crate independently (`0.1.0`) means unchanged
historical snapshots (such as `6.18`) do not need to be re-published to
crates.io on subsequent `sashiko` releases. When a snapshot is
regenerated, its crate version is bumped once and updated in root
`Cargo.toml`.

### 4. Root `build.rs`, `prompt_bundle.rs`, and `Cargo.toml`

- **Root `build.rs`:**
  - In `collect_files`, skip any subdirectory containing a `Cargo.toml`
    so sub-packaged notes crates are never double-embedded in
    `PROMPT_BUNDLE_FILES`.
  - Emit `CORE_BUNDLE_FINGERPRINT: u64` alongside `PROMPT_BUNDLE_FILES`
    (all hand-written prompts, maintainer notes, and smaller in-tree
    notes such as `gcc/notes/17/` remain embedded as `&'static [u8]`).
- **`src/prompt_bundle.rs`:**
  - Registers all linked notes crates in a static `NOTES_BUNDLES` slice:
    `NotesBundle { prefix, fingerprint, bundle_gz }`.
  - Computes `prompt_bundle_revision() -> &'static str` via `LazyLock`
    combining `CORE_BUNDLE_FINGERPRINT` and every `(prefix, fingerprint)`
    in `NOTES_BUNDLES` into `prompts-{combined:016x}`. This is O(1) and
    requires zero decompression when the installed cache directory
    already contains `.sashiko-prompts-complete`, while guaranteeing
    that editing any core prompt or any notes crate invalidates the
    installed revision (both in local builds and in `cargo install`
    builds from crates.io).
  - `install_prompt_bundle` writes `PROMPT_BUNDLE_FILES`, then unpacks
    and writes every crate in `NOTES_BUNDLES`, rejecting any path
    outside the crate's declared `prefix` or colliding with an already
    written path, before writing `.sashiko-prompts-complete`.
  - `src/benchmark.rs` reads `prompt_bundle::prompt_bundle_revision()`.
- **Root `Cargo.toml` `[package].exclude`:**
  - Also exclude unreferenced/non-build repo assets (`static/logo_large.png`,
    `scripts/`, `.github/`, `GEMINI.md`, `AGENTS.md`, `PRESS.md`,
    `CONTRIBUTING.md`, `Dockerfile`, `Makefile`, `docs/*.md`), while
    keeping `include_str!`-ed `static/robots.txt` and
    `docs/examples/Settings.example.toml` as well as runtime web assets
    (`static/index.html`, `static/logo.png`, `static/favicon.ico`).

### 5. Publishing Order

When publishing a new release to crates.io:
1. Publish `sashiko-notes-pack` (only when its version changes).
2. Publish any new or bumped `sashiko-*-notes-*` crates (e.g.
   `sashiko-linux-notes-6-18`, `sashiko-linux-notes-7-3`).
3. Publish `sashiko`.

### 6. Testing

- Unit tests in `crates/sashiko-notes-pack` covering deterministic
  roundtrip pack/unpack, fingerprint stability, path traversal
  rejection, truncated/corrupt archive rejection, and `.facts.json`
  filtering.
- Unit tests in `src/prompt_bundle.rs` verifying:
  - Every `NOTES_BUNDLES` archive decodes cleanly, every path stays
    under its `prefix`, no duplicate paths exist across core + notes
    crates, and recomputed fingerprints match compile-time `FINGERPRINT`.
  - `install_prompt_bundle(true)` materializes `kernel/notes/6.18/manifest.json`,
    `kernel/notes/7.3/manifest.json`, and unit notes on disk so
    `notes::select::load_sets` finds both sets.
- `cargo package --list` and `.crate` size verification confirming every
  published crate is well below 10 MiB.
