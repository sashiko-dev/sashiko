// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::project::ProjectId;

include!(concat!(env!("OUT_DIR"), "/prompts_generated.rs"));

#[cfg(test)]
#[path = "prompt_fingerprint.rs"]
mod prompt_fingerprint;

const COMPLETE_MARKER: &str = ".sashiko-prompts-complete";

struct NotesBundle {
    prefix: &'static str,
    fingerprint: u64,
    bundle_gz: &'static [u8],
}

/// Externally packaged, gzip-compressed code-notes data crates linked into the
/// binary and unpacked into the prompt bundle cache alongside
/// `PROMPT_BUNDLE_FILES`.
const NOTES_BUNDLES: &[NotesBundle] = &[
    NotesBundle {
        prefix: sashiko_linux_notes_6_18::PREFIX,
        fingerprint: sashiko_linux_notes_6_18::FINGERPRINT,
        bundle_gz: sashiko_linux_notes_6_18::BUNDLE_GZ,
    },
    NotesBundle {
        prefix: sashiko_linux_notes_7_3::PREFIX,
        fingerprint: sashiko_linux_notes_7_3::FINGERPRINT,
        bundle_gz: sashiko_linux_notes_7_3::BUNDLE_GZ,
    },
];

static PROMPT_BUNDLE_REVISION_CACHE: LazyLock<String> = LazyLock::new(|| {
    let mut hasher = DefaultHasher::new();
    CORE_BUNDLE_FINGERPRINT.hash(&mut hasher);
    for bundle in NOTES_BUNDLES {
        bundle.prefix.hash(&mut hasher);
        bundle.fingerprint.hash(&mut hasher);
    }
    format!("prompts-{:016x}", hasher.finish())
});

/// Revision identifier covering both `PROMPT_BUNDLE_FILES` and every linked
/// `NOTES_BUNDLES` data crate. Computed in O(1) without decompressing archives.
pub fn prompt_bundle_revision() -> &'static str {
    PROMPT_BUNDLE_REVISION_CACHE.as_str()
}

/// The installed prompt directory for a project.
///
/// A missing directory is an error rather than a path returned anyway. Every
/// `@include` resolves against this root and silently yields nothing when the
/// file is absent, which is deliberate for an optional guide but would turn a
/// project with no prompts at all into a review that runs with an empty system
/// prompt and reports nothing.
pub fn project_prompts_path(profile: impl Into<crate::project::ReviewProfile>) -> Result<PathBuf> {
    let project = profile.into();
    let root = install_prompt_bundle(false)?;
    let path = root.join(project.prompt_dir());
    if !path.is_dir() {
        anyhow::bail!(
            "no prompts for project {project}: expected a {} directory in the prompt bundle at {}",
            project.prompt_dir(),
            path.display()
        );
    }
    Ok(path)
}

/// Returns the compiled-in content of `kernel/severity.md`.
pub fn kernel_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "kernel/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("kernel/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `sashiko/severity.md`.
pub fn sashiko_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "sashiko/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("sashiko/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `gcc/severity.md`.
pub fn gcc_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "gcc/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("gcc/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `qemu/severity.md`.
pub fn qemu_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "qemu/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("qemu/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `zephyr/severity.md`.
pub fn zephyr_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "zephyr/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("zephyr/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `e2fsprogs/severity.md`.
pub fn e2fsprogs_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "e2fsprogs/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("e2fsprogs/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `llvm/severity.md`.
pub fn llvm_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "llvm/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("llvm/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `binutils-gdb/severity.md`.
pub fn binutils_gdb_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "binutils-gdb/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("binutils-gdb/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `openjdk/severity.md`.
pub fn openjdk_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "openjdk/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("openjdk/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in content of `cpython/severity.md`.
pub fn cpython_severity_guide() -> &'static str {
    PROMPT_BUNDLE_FILES
        .iter()
        .find(|(path, _)| *path == "cpython/severity.md")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .expect("cpython/severity.md must exist in prompt bundle")
}

/// Returns the compiled-in severity guide for `project`.
pub fn severity_guide(project: ProjectId) -> &'static str {
    match project {
        ProjectId::Linux => kernel_severity_guide(),
        ProjectId::Sashiko => sashiko_severity_guide(),
        ProjectId::Gcc => gcc_severity_guide(),
        ProjectId::Qemu => qemu_severity_guide(),
        ProjectId::Zephyr => zephyr_severity_guide(),
        ProjectId::E2fsprogs => e2fsprogs_severity_guide(),
        ProjectId::Llvm => llvm_severity_guide(),
        ProjectId::BinutilsGdb => binutils_gdb_severity_guide(),
        ProjectId::Openjdk => openjdk_severity_guide(),
        ProjectId::Cpython => cpython_severity_guide(),
    }
}

pub fn install_prompt_bundle(force: bool) -> Result<PathBuf> {
    let root = prompt_bundle_root()?;
    install_prompt_bundle_into(&root, force)?;
    Ok(root)
}

fn install_prompt_bundle_into(root: &Path, force: bool) -> Result<()> {
    let marker = root.join(COMPLETE_MARKER);

    if !force && marker.exists() {
        return Ok(());
    }

    if force && root.exists() {
        std::fs::remove_dir_all(root)
            .with_context(|| format!("failed to remove {}", root.display()))?;
    }

    let mut written = HashSet::with_capacity(PROMPT_BUNDLE_FILES.len());
    for (relative, content) in PROMPT_BUNDLE_FILES {
        write_bundle_file(root, relative, content)?;
        written.insert((*relative).to_string());
    }

    for bundle in NOTES_BUNDLES {
        let entries = sashiko_notes_pack::unpack_notes_bundle(bundle.bundle_gz)
            .with_context(|| format!("failed to unpack notes bundle {}", bundle.prefix))?;
        let required_prefix = format!("{}/", bundle.prefix);
        for (relative, content) in entries {
            if !relative.starts_with(&required_prefix) {
                anyhow::bail!(
                    "notes bundle {} contained out-of-prefix path {}",
                    bundle.prefix,
                    relative
                );
            }
            if !written.insert(relative.clone()) {
                anyhow::bail!("duplicate prompt bundle path {}", relative);
            }
            write_bundle_file(root, &relative, &content)?;
        }
    }

    std::fs::write(&marker, prompt_bundle_revision())
        .with_context(|| format!("failed to write {}", marker.display()))?;

    Ok(())
}

fn write_bundle_file(root: &Path, relative: &str, content: &[u8]) -> Result<()> {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(&path, content)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

pub fn prompt_bundle_root() -> Result<PathBuf> {
    Ok(crate::utils::data_home()?
        .join("sashiko/prompts")
        .join(prompt_bundle_revision()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prompt_bundle_contains_kernel_false_positive_guide() {
        assert!(
            PROMPT_BUNDLE_FILES
                .iter()
                .any(|(path, _)| *path == "kernel/false-positive-guide.md")
        );
    }

    #[test]
    fn test_prompt_bundle_revision_covers_every_file() {
        // The installed bundle is reused while its revision is unchanged, so
        // the revision must account for every core file and every linked
        // compressed notes crate.
        let core_fp = prompt_fingerprint::content_fingerprint(PROMPT_BUNDLE_FILES.iter().copied());
        assert_eq!(core_fp, CORE_BUNDLE_FINGERPRINT);

        let mut all_paths: HashSet<String> = PROMPT_BUNDLE_FILES
            .iter()
            .map(|(p, _)| (*p).to_string())
            .collect();

        let mut hasher = DefaultHasher::new();
        core_fp.hash(&mut hasher);
        for bundle in NOTES_BUNDLES {
            let entries = sashiko_notes_pack::unpack_notes_bundle(bundle.bundle_gz).unwrap();
            assert!(
                !entries.is_empty(),
                "notes bundle {} is empty",
                bundle.prefix
            );
            let required_prefix = format!("{}/", bundle.prefix);
            for (path, _) in &entries {
                assert!(
                    path.starts_with(&required_prefix),
                    "notes bundle {} contained out-of-prefix path {path}",
                    bundle.prefix
                );
                assert!(
                    all_paths.insert(path.clone()),
                    "duplicate path across prompt bundles: {path}"
                );
            }
            let refs: Vec<(&str, &[u8])> = entries
                .iter()
                .map(|(p, b)| (p.as_str(), b.as_slice()))
                .collect();
            let unpacked_fp = sashiko_notes_pack::content_fingerprint(refs.iter().copied());
            assert_eq!(
                unpacked_fp, bundle.fingerprint,
                "fingerprint mismatch for notes bundle {}",
                bundle.prefix
            );
            bundle.prefix.hash(&mut hasher);
            unpacked_fp.hash(&mut hasher);
        }

        let expected_rev = format!("prompts-{:016x}", hasher.finish());
        assert_eq!(prompt_bundle_revision(), expected_rev);
    }

    #[test]
    fn test_install_prompt_bundle_unpacks_linux_notes_crates() {
        // Sub-packaged Linux notes crates must not be double-embedded in
        // PROMPT_BUNDLE_FILES.
        assert!(
            !PROMPT_BUNDLE_FILES
                .iter()
                .any(|(p, _)| p.starts_with("kernel/notes/6.18/")
                    || p.starts_with("kernel/notes/7.3/")),
            "Linux notes crates must not be double-embedded in PROMPT_BUNDLE_FILES"
        );

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(prompt_bundle_revision());
        install_prompt_bundle_into(&root, true).unwrap();

        let sets = crate::notes::select::load_sets(&root.join("kernel"));
        let names: Vec<&str> = sets.iter().map(|s| s.manifest.set.as_str()).collect();
        assert_eq!(names, vec!["6.18", "7.3"]);
        for set in &sets {
            assert!(
                !set.manifest.units.is_empty(),
                "unpacked set {} must contain units",
                set.manifest.set
            );
        }
    }

    #[test]
    fn test_kernel_severity_guide_not_empty() {
        let guide = kernel_severity_guide();
        assert!(guide.contains("# Severity Levels"));
        assert!(guide.contains("## Critical"));
        assert!(guide.contains("## High"));
        assert!(guide.contains("Documentation/process/threat-model.rst"));
        assert!(guide.contains("kselftests"));
        assert!(guide.contains("debugfs"));
    }

    #[test]
    fn test_sashiko_severity_guide_not_empty() {
        let guide = sashiko_severity_guide();
        assert!(guide.contains("# Severity Levels"));
        assert!(guide.contains("Sashiko is not an operating system kernel"));
        assert_eq!(severity_guide(ProjectId::Linux), kernel_severity_guide());
        assert_eq!(severity_guide(ProjectId::Sashiko), sashiko_severity_guide());
        assert_eq!(severity_guide(ProjectId::Gcc), gcc_severity_guide());
    }

    #[test]
    fn test_gcc_severity_guide_not_empty() {
        let guide = gcc_severity_guide();
        assert!(guide.contains("# Severity Levels"));
        assert!(guide.contains("wrong-code"));
    }

    #[test]
    fn test_prompt_bundle_root_uses_xdg_data_home() {
        let temp = tempfile::tempdir().unwrap();
        let old_xdg = std::env::var_os("XDG_DATA_HOME");
        unsafe {
            std::env::set_var("XDG_DATA_HOME", temp.path());
        }

        assert_eq!(
            prompt_bundle_root().unwrap(),
            temp.path()
                .join("sashiko/prompts")
                .join(prompt_bundle_revision())
        );

        unsafe {
            if let Some(value) = old_xdg {
                std::env::set_var("XDG_DATA_HOME", value);
            } else {
                std::env::remove_var("XDG_DATA_HOME");
            }
        }
    }

    #[test]
    fn test_sashiko_prompt_bundle_integrity() {
        let required_framing = [
            "sashiko/review-core.md",
            "sashiko/severity.md",
            "sashiko/false-positive-guide.md",
            "sashiko/prompt-injection.md",
            "sashiko/security-audit.md",
            "sashiko/github-summary-template.md",
            "sashiko/maintainers/general.md",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing framing file in bundle: {path}"
            );
        }
    }

    #[test]
    fn test_kernel_prompt_bundle_integrity() {
        // The files the Linux review loads by name; a name with no file
        // behind it loads as nothing, so a missing one would go unnoticed.
        for path in [
            "kernel/severity.md",
            "kernel/false-positive-guide.md",
            "kernel/inline-template.md",
            "kernel/callstack.md",
            "kernel/locking.md",
            "kernel/performance.md",
            "kernel/tla.md",
        ] {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing file in bundle: {path}"
            );
        }
    }
    #[test]
    fn test_gcc_prompt_bundle_integrity() {
        let required_framing = [
            "gcc/review-core.md",
            "gcc/severity.md",
            "gcc/false-positive-guide.md",
            "gcc/inline-template.md",
            "gcc/maintainers/general.md",
            "gcc/maintainers/c-cpp-frontend.md",
            "gcc/maintainers/middle-end.md",
            "gcc/maintainers/rtl-backend.md",
            "gcc/maintainers/libstdcxx.md",
            "gcc/maintainers/testsuite.md",
            "gcc/notes/profile.toml",
            "gcc/notes/17/manifest.json",
            "gcc/notes/17/units/tree-optimization.md",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing GCC framing file in bundle: {path}"
            );
        }
    }

    #[test]
    fn gnome_prompt_bundle_includes_all_guides() {
        for path in [
            "gnome/review-core.md",
            "gnome/false-positive-guide.md",
            "gnome/severity.md",
            "gnome/report-template.md",
        ] {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing {path}"
            );
        }
    }

    #[test]
    fn test_qemu_prompt_bundle_integrity() {
        let required_framing = [
            "qemu/review-core.md",
            "qemu/severity.md",
            "qemu/false-positive-guide.md",
            "qemu/report-template.md",
            "qemu/maintainers/general.md",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing QEMU framing file in bundle: {path}"
            );
        }
    }

    #[test]
    fn test_zephyr_prompt_bundle_integrity() {
        let required_framing = [
            "zephyr/review-core.md",
            "zephyr/severity.md",
            "zephyr/false-positive-guide.md",
            "zephyr/report-template.md",
            "zephyr/maintainers/general.md",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing Zephyr framing file in bundle: {path}"
            );
        }
    }

    #[test]
    fn test_e2fsprogs_prompt_bundle_integrity() {
        let guide = e2fsprogs_severity_guide();
        assert!(guide.contains("# Severity Levels"));
        assert!(guide.contains("e2fsprogs"));
        assert_eq!(
            severity_guide(ProjectId::E2fsprogs),
            e2fsprogs_severity_guide()
        );

        let required_framing = [
            "e2fsprogs/review-core.md",
            "e2fsprogs/severity.md",
            "e2fsprogs/false-positive-guide.md",
            "e2fsprogs/inline-template.md",
            "e2fsprogs/maintainers/general.md",
            "e2fsprogs/maintainers/libext2fs.md",
            "e2fsprogs/maintainers/e2fsck.md",
            "e2fsprogs/maintainers/tools.md",
            "e2fsprogs/maintainers/fuse.md",
            "e2fsprogs/maintainers/support-libs.md",
            "e2fsprogs/maintainers/tests.md",
            "e2fsprogs/notes/profile.toml",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing e2fsprogs framing file in bundle: {path}"
            );
        }
    }

    #[test]
    fn test_llvm_prompt_bundle_integrity() {
        let guide = llvm_severity_guide();
        assert!(guide.contains("# Severity Levels"));
        assert!(guide.contains("compiler"));
        assert_eq!(severity_guide(ProjectId::Llvm), llvm_severity_guide());

        let required_framing = [
            "llvm/review-core.md",
            "llvm/severity.md",
            "llvm/false-positive-guide.md",
            "llvm/inline-template.md",
            "llvm/maintainers/general.md",
            "llvm/maintainers/clang-frontend.md",
            "llvm/maintainers/llvm-ir.md",
            "llvm/maintainers/llvm-backend.md",
            "llvm/maintainers/llvm-test.md",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing LLVM framing file in bundle: {path}"
            );
        }
    }

    #[test]
    fn test_binutils_gdb_prompt_bundle_integrity() {
        let guide = binutils_gdb_severity_guide();
        assert!(guide.contains("# Severity Levels"));
        assert!(guide.contains("binutils"));
        assert_eq!(
            severity_guide(ProjectId::BinutilsGdb),
            binutils_gdb_severity_guide()
        );

        let required_framing = [
            "binutils-gdb/review-core.md",
            "binutils-gdb/severity.md",
            "binutils-gdb/false-positive-guide.md",
            "binutils-gdb/inline-template.md",
            "binutils-gdb/maintainers/general.md",
            "binutils-gdb/maintainers/bfd.md",
            "binutils-gdb/maintainers/binutils.md",
            "binutils-gdb/maintainers/gas.md",
            "binutils-gdb/maintainers/ld.md",
            "binutils-gdb/maintainers/gdb.md",
            "binutils-gdb/maintainers/gdbserver.md",
            "binutils-gdb/maintainers/sim.md",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing binutils-gdb framing file in bundle: {path}"
            );
        }
    }

    #[test]
    fn test_cpython_prompt_bundle_integrity() {
        let guide = cpython_severity_guide();
        assert!(guide.contains("# Severity Levels"));
        assert!(guide.contains("CPython"));
        assert_eq!(severity_guide(ProjectId::Cpython), cpython_severity_guide());

        let required_framing = [
            "cpython/review-core.md",
            "cpython/severity.md",
            "cpython/false-positive-guide.md",
            "cpython/inline-template.md",
            "cpython/maintainers/general.md",
            "cpython/maintainers/capi-runtime.md",
            "cpython/maintainers/stdlib-python.md",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing cpython framing file in bundle: {path}"
            );
        }
    }

    #[test]
    fn test_openjdk_prompt_bundle_integrity() {
        let guide = openjdk_severity_guide();
        assert!(guide.contains("# Severity Levels"));
        assert!(guide.contains("OpenJDK"));
        assert_eq!(severity_guide(ProjectId::Openjdk), openjdk_severity_guide());

        let required_framing = [
            "openjdk/review-core.md",
            "openjdk/severity.md",
            "openjdk/false-positive-guide.md",
            "openjdk/inline-template.md",
            "openjdk/maintainers/general.md",
            "openjdk/maintainers/hotspot.md",
            "openjdk/maintainers/core-libs.md",
            "openjdk/maintainers/javac.md",
        ];
        for path in required_framing {
            assert!(
                PROMPT_BUNDLE_FILES.iter().any(|(p, _)| *p == path),
                "missing openjdk framing file in bundle: {path}"
            );
        }
    }
}
