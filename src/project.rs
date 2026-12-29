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

//! The codebase an instance of Sashiko reviews.
//!
//! Sashiko began as a Linux kernel reviewer, and the things that made it one
//! were spread across the tree as defaults rather than named as choices: which
//! prompt directory to load, whether a MAINTAINERS file is worth indexing,
//! which review workflow to run. Naming the project turns each of those from a
//! default into an answer, so a second codebase has something to attach to.
//!
//! One process serves one project. There is no per-request project and no
//! project column in the database; a second project is a second instance with
//! its own configuration, database and port.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The codebase under review.
///
/// Linux is the default so that an existing deployment, which names no project
/// anywhere, keeps behaving exactly as it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ProjectId {
    #[default]
    Linux,
    Sashiko,
    Gcc,
    Qemu,
    Zephyr,
    E2fsprogs,
    Llvm,
    #[serde(rename = "binutils-gdb")]
    BinutilsGdb,
    Openjdk,
    Cpython,
}

const NETWORK_URL_SCHEMES: [&str; 4] = ["https", "http", "git", "ssh"];

fn clean_repo_path(raw: &str) -> Option<String> {
    let path = raw
        .split(['?', '#'])
        .next()
        .unwrap_or(raw)
        .trim_matches('/');
    if path.is_empty() {
        return None;
    }
    let path = path.strip_suffix(".git").unwrap_or(path);
    (!path.is_empty()).then(|| path.trim_end_matches('/').to_ascii_lowercase())
}

fn network_repo_parts(url: &str) -> Option<(String, String)> {
    let url = url.to_ascii_lowercase();
    if let Some((scheme, rest)) = url.split_once("://") {
        if !NETWORK_URL_SCHEMES.contains(&scheme) {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        let remainder = &rest[end..];
        if authority.is_empty()
            || authority.contains('\\')
            || remainder.starts_with('?')
            || remainder.starts_with('#')
        {
            return None;
        }
        let host_port = match authority.split_once('@') {
            Some((userinfo, host_port)) => {
                if userinfo.is_empty()
                    || host_port.contains('@')
                    || !userinfo
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                {
                    return None;
                }
                host_port
            }
            None => authority,
        };
        let host = match host_port.split_once(':') {
            Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
                host
            }
            Some(_) => return None,
            None => host_port,
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        {
            return None;
        }
        let path = remainder.strip_prefix('/')?;
        let path = clean_repo_path(path)?;
        return Some((host.to_string(), path));
    }
    // SCP-style remote such as git@github.com:openjdk/jdk.git
    let (before, after) = url.split_once(':')?;
    if before.contains('/')
        || before.contains('\\')
        || after.starts_with('/')
        || after.contains(['?', '#'])
    {
        return None;
    }
    let host = match before.split_once('@') {
        Some((userinfo, host)) => {
            if userinfo.is_empty()
                || host.contains('@')
                || !userinfo
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return None;
            }
            host
        }
        None => before,
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        return None;
    }
    let path = clean_repo_path(after)?;
    Some((host.to_string(), path))
}

impl ProjectId {
    /// The name this project is selected by: on the command line, in the
    /// environment, and in the configuration file.
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectId::Linux => "linux",
            ProjectId::Sashiko => "sashiko",
            ProjectId::Gcc => "gcc",
            ProjectId::Qemu => "qemu",
            ProjectId::Zephyr => "zephyr",
            ProjectId::E2fsprogs => "e2fsprogs",
            ProjectId::Llvm => "llvm",
            ProjectId::BinutilsGdb => "binutils-gdb",
            ProjectId::Openjdk => "openjdk",
            ProjectId::Cpython => "cpython",
        }
    }

    /// Human-readable display name for UI headers and titles.
    pub fn display_name(self) -> &'static str {
        match self {
            ProjectId::Linux => "Linux",
            ProjectId::Sashiko => "Sashiko",
            ProjectId::Gcc => "GCC",
            ProjectId::Qemu => "QEMU",
            ProjectId::Zephyr => "Zephyr",
            ProjectId::E2fsprogs => "e2fsprogs",
            ProjectId::Llvm => "LLVM",
            ProjectId::BinutilsGdb => "binutils-gdb",
            ProjectId::Openjdk => "OpenJDK",
            ProjectId::Cpython => "CPython",
        }
    }

    /// The upstream development branch, independent of a fork's URL.
    pub fn mainline_branch(self) -> &'static str {
        match self {
            ProjectId::Linux
            | ProjectId::Gcc
            | ProjectId::Qemu
            | ProjectId::E2fsprogs
            | ProjectId::BinutilsGdb
            | ProjectId::Openjdk => "master",
            ProjectId::Sashiko | ProjectId::Zephyr | ProjectId::Llvm | ProjectId::Cpython => "main",
        }
    }

    /// URL hints for selecting this project's upstream and known mirrors.
    pub fn matches_upstream_url(self, url: &str) -> bool {
        let url = url.to_ascii_lowercase();
        match self {
            ProjectId::Linux => url.contains("torvalds/linux"),
            ProjectId::Sashiko => url.contains("sashiko-dev/sashiko"),
            ProjectId::Gcc => {
                url.contains("gcc.gnu.org/git/gcc")
                    || url.contains("gnutools/gcc")
                    || url.contains("gcc-mirror/gcc")
            }
            ProjectId::Qemu => {
                url.contains("qemu-project/qemu")
                    || url.contains("qemu.org")
                    || url.contains("qemu/qemu")
            }
            ProjectId::Zephyr => url.contains("zephyrproject-rtos/zephyr"),
            ProjectId::E2fsprogs => {
                url.contains("fs/ext2/e2fsprogs")
                    || url.contains("tytso/e2fsprogs")
                    || url.contains("e2fsprogs.git.sourceforge.net")
            }
            ProjectId::Llvm => {
                url.contains("llvm/llvm-project")
                    || url.contains("llvm-project.git")
                    || url.contains("llvm.org/git/llvm")
            }
            ProjectId::BinutilsGdb => url.contains("binutils-gdb"),
            ProjectId::Openjdk => {
                let Some((host, path)) = network_repo_parts(&url) else {
                    return false;
                };
                match host.as_str() {
                    "github.com" => path == "openjdk/jdk",
                    "git.openjdk.org" | "git.openjdk.java.net" => path == "jdk",
                    _ => false,
                }
            }
            ProjectId::Cpython => {
                let Some((host, path)) = network_repo_parts(&url) else {
                    return false;
                };
                match host.as_str() {
                    "github.com" => path == "python/cpython",
                    _ => false,
                }
            }
        }
    }

    /// The subdirectory of the installed prompt bundle holding this project's
    /// prompts.
    ///
    /// This is not [`ProjectId::as_str`]. The kernel prompts are vendored from
    /// an upstream tree that calls the directory `kernel`, and renaming it
    /// would fork that tree for no reason. Keeping the two names apart is what
    /// lets a project's selector and its prompt directory disagree. First-party
    /// prompts under `projects/<selector>/prompts/` are bundled into this
    /// directory through [`crate::prompt_namespaces::PROJECT_PROMPT_NAMESPACES`].
    pub fn prompt_dir(self) -> &'static str {
        match self {
            ProjectId::Linux => "kernel",
            ProjectId::Sashiko => "sashiko",
            ProjectId::Gcc => "gcc",
            ProjectId::Qemu => "qemu",
            ProjectId::Zephyr => "zephyr",
            ProjectId::E2fsprogs => "e2fsprogs",
            ProjectId::Llvm => "llvm",
            ProjectId::BinutilsGdb => "binutils-gdb",
            ProjectId::Openjdk => "openjdk",
            ProjectId::Cpython => "cpython",
        }
    }

    /// Whether this project has a MAINTAINERS file worth indexing at startup.
    ///
    /// Indexing one is several seconds of work against a tree that may not have
    /// the file at all, and everything downstream of the index is Linux-only.
    pub fn uses_maintainers(self) -> bool {
        match self {
            ProjectId::Linux => true,
            ProjectId::Sashiko
            | ProjectId::Gcc
            | ProjectId::Qemu
            | ProjectId::Zephyr
            | ProjectId::E2fsprogs
            | ProjectId::Llvm
            | ProjectId::BinutilsGdb
            | ProjectId::Openjdk
            | ProjectId::Cpython => false,
        }
    }

    /// Automated bots whose reports are trusted in prior-version feedback.
    ///
    /// Build and fuzzing bots report mechanically observed failures (compiler
    /// errors, sanitizer splats with reproducers), so their claims are
    /// almost always right. Only addresses listed here earn that trust;
    /// every other bot-like identity stays low trust.
    pub fn trusted_bots(self) -> crate::authority::TrustedBots {
        match self {
            ProjectId::Linux => {
                crate::authority::TrustedBots(&["lkp@intel.com", "*@syzkaller.appspotmail.com"])
            }
            ProjectId::Sashiko
            | ProjectId::Gcc
            | ProjectId::Qemu
            | ProjectId::Zephyr
            | ProjectId::E2fsprogs
            | ProjectId::Llvm
            | ProjectId::BinutilsGdb
            | ProjectId::Openjdk
            | ProjectId::Cpython => crate::authority::TrustedBots(&[]),
        }
    }

    /// The path to the file holding this project's tracked mailing lists and
    /// outbound email routing policy.
    pub fn mailing_lists_path(self) -> &'static str {
        match self {
            ProjectId::Linux => "projects/linux/mailing_lists.toml",
            ProjectId::Sashiko => "projects/sashiko/mailing_lists.toml",
            ProjectId::Gcc => "projects/gcc/mailing_lists.toml",
            ProjectId::Qemu => "projects/qemu/mailing_lists.toml",
            ProjectId::Zephyr => "projects/zephyr/mailing_lists.toml",
            ProjectId::E2fsprogs => "projects/e2fsprogs/mailing_lists.toml",
            ProjectId::Llvm => "projects/llvm/mailing_lists.toml",
            ProjectId::BinutilsGdb => "projects/binutils-gdb/mailing_lists.toml",
            ProjectId::Openjdk => "projects/openjdk/mailing_lists.toml",
            ProjectId::Cpython => "projects/cpython/mailing_lists.toml",
        }
    }

    /// The path to this project's bug and embargo access grants
    /// ([`crate::bugs_access`]). A missing file means no grants.
    pub fn bugs_access_path(self) -> &'static str {
        match self {
            ProjectId::Linux => "projects/linux/bugs_access.toml",
            ProjectId::Sashiko => "projects/sashiko/bugs_access.toml",
            ProjectId::Gcc => "projects/gcc/bugs_access.toml",
            ProjectId::Qemu => "projects/qemu/bugs_access.toml",
            ProjectId::Zephyr => "projects/zephyr/bugs_access.toml",
            ProjectId::E2fsprogs => "projects/e2fsprogs/bugs_access.toml",
            ProjectId::Llvm => "projects/llvm/bugs_access.toml",
            ProjectId::BinutilsGdb => "projects/binutils-gdb/bugs_access.toml",
            ProjectId::Openjdk => "projects/openjdk/bugs_access.toml",
            ProjectId::Cpython => "projects/cpython/bugs_access.toml",
        }
    }

    /// Where this project's code comes from: the tree `sashiko repo sync`
    /// clones and the daemon reviews patches against.
    pub fn upstream(self) -> Upstream {
        match self {
            ProjectId::Linux => Upstream {
                url: "https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git",
                // Several GB, served from a CDN: a clone that starts from it
                // takes only the last few days of history from the git server.
                seed: Seed::Bundle(
                    "https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/clone.bundle",
                ),
            },
            ProjectId::Sashiko => Upstream {
                url: "https://github.com/sashiko-dev/sashiko.git",
                seed: Seed::None,
            },
            ProjectId::Gcc => Upstream {
                url: "git://gcc.gnu.org/git/gcc.git",
                seed: Seed::Mirror("https://github.com/gnutools/gcc.git"),
            },
            ProjectId::Qemu => Upstream {
                url: "https://gitlab.com/qemu-project/qemu.git",
                seed: Seed::None,
            },
            ProjectId::Zephyr => Upstream {
                url: "https://github.com/zephyrproject-rtos/zephyr.git",
                seed: Seed::None,
            },
            ProjectId::E2fsprogs => Upstream {
                url: "https://git.kernel.org/pub/scm/fs/ext2/e2fsprogs.git",
                seed: Seed::Mirror("https://github.com/tytso/e2fsprogs.git"),
            },
            ProjectId::Llvm => Upstream {
                url: "https://github.com/llvm/llvm-project.git",
                seed: Seed::None,
            },
            ProjectId::BinutilsGdb => Upstream {
                url: "https://sourceware.org/git/binutils-gdb.git",
                seed: Seed::Mirror("https://github.com/gnutools/binutils-gdb.git"),
            },
            ProjectId::Openjdk => Upstream {
                url: "https://github.com/openjdk/jdk.git",
                seed: Seed::None,
            },
            ProjectId::Cpython => Upstream {
                url: "https://github.com/python/cpython.git",
                seed: Seed::None,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewProfile {
    Project(ProjectId),
    Gnome,
}

impl Default for ReviewProfile {
    fn default() -> Self {
        ProjectId::default().into()
    }
}

impl From<ProjectId> for ReviewProfile {
    fn from(project: ProjectId) -> Self {
        Self::Project(project)
    }
}

impl FromStr for ReviewProfile {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if name.trim().eq_ignore_ascii_case("gnome") {
            return Ok(Self::Gnome);
        }
        name.parse::<ProjectId>()
            .map(Self::Project)
            .map_err(|e| format!("{e}, gnome"))
    }
}

impl fmt::Display for ReviewProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ReviewProfile {
    pub(crate) fn normalizes_commit_trailers(self) -> bool {
        !matches!(
            self,
            Self::Project(ProjectId::Gcc)
                | Self::Gnome
                | Self::Project(ProjectId::Openjdk)
                | Self::Project(ProjectId::Cpython)
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project(project) => project.as_str(),
            Self::Gnome => "gnome",
        }
    }
    pub fn prompt_dir(self) -> &'static str {
        match self {
            Self::Project(project) => project.prompt_dir(),
            Self::Gnome => "gnome",
        }
    }
}

/// The repository a project's tree is cloned from and kept up to date with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Upstream {
    /// Where `origin` points and every fetch comes from.
    pub url: &'static str,
    /// A faster source for the initial clone.
    pub seed: Seed,
}

/// A faster source for a project's initial clone than its upstream.
///
/// A seed only ever saves time: a clone whose seed fails is retried from the
/// upstream alone, so a seed going stale or away degrades a first clone to a
/// slow one rather than to a failed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seed {
    /// The upstream alone.
    None,
    /// A git bundle downloaded before the clone talks to the upstream, which
    /// then sends only what the bundle lacks.
    Bundle(&'static str),
    /// A mirror cloned first. `origin` is then pointed at the upstream and
    /// fetched, so only the difference comes from it.
    Mirror(&'static str),
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProjectId {
    type Err = UnknownProject;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "linux" => Ok(ProjectId::Linux),
            "sashiko" => Ok(ProjectId::Sashiko),
            "gcc" => Ok(ProjectId::Gcc),
            "qemu" => Ok(ProjectId::Qemu),
            "zephyr" => Ok(ProjectId::Zephyr),
            "e2fsprogs" => Ok(ProjectId::E2fsprogs),
            "llvm" => Ok(ProjectId::Llvm),
            "binutils-gdb" => Ok(ProjectId::BinutilsGdb),
            "openjdk" => Ok(ProjectId::Openjdk),
            "cpython" => Ok(ProjectId::Cpython),
            _ => Err(UnknownProject(s.to_string())),
        }
    }
}

/// A project name that does not name a project.
///
/// This carries the rejected input because it is reported to whoever typed it,
/// and a bare "unknown project" gives them nothing to correct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownProject(pub String);

impl fmt::Display for UnknownProject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown project {:?}, expected one of: ", self.0)?;
        let mut first = true;
        for project in ProjectId::ALL {
            if !first {
                f.write_str(", ")?;
            }
            f.write_str(project.as_str())?;
            first = false;
        }
        Ok(())
    }
}

impl std::error::Error for UnknownProject {}

impl ProjectId {
    /// Every project, for error messages and for tests that must cover them
    /// all. Adding a variant without adding it here fails the exhaustiveness
    /// test below.
    pub const ALL: &'static [ProjectId] = &[
        ProjectId::Linux,
        ProjectId::Sashiko,
        ProjectId::Gcc,
        ProjectId::Qemu,
        ProjectId::Zephyr,
        ProjectId::E2fsprogs,
        ProjectId::Llvm,
        ProjectId::BinutilsGdb,
        ProjectId::Openjdk,
        ProjectId::Cpython,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_is_a_local_review_profile() {
        let profile = " GNOME ".parse::<ReviewProfile>().unwrap();
        assert_eq!(profile, ReviewProfile::Gnome);
        assert_eq!(profile.to_string(), "gnome");
        assert_eq!(profile.prompt_dir(), "gnome");
        assert!(!profile.normalizes_commit_trailers());
        assert!("gnome".parse::<ProjectId>().is_err());
        assert!(
            crate::prompt_namespaces::PROJECT_PROMPT_NAMESPACES
                .contains(&("gnome", profile.prompt_dir()))
        );
    }

    #[test]
    fn test_prompt_namespaces_match_prompt_dirs() {
        // build.rs bundles projects/<dir>/prompts/ under the namespace in
        // this table; a project must read its prompts from the same place.
        for project in ProjectId::ALL {
            let namespace = crate::prompt_namespaces::PROJECT_PROMPT_NAMESPACES
                .iter()
                .find(|(dir, _)| *dir == project.as_str())
                .map(|(_, namespace)| *namespace);
            assert_eq!(
                namespace,
                Some(project.prompt_dir()),
                "PROJECT_PROMPT_NAMESPACES disagrees with prompt_dir() for {project}"
            );
        }
    }

    #[test]
    fn test_all_lists_every_project() {
        // A variant missing from ALL would silently drop out of the error
        // message and out of every test that iterates it, so the count is
        // checked against a match the compiler forces to stay exhaustive.
        for project in ProjectId::ALL {
            match project {
                ProjectId::Linux
                | ProjectId::Sashiko
                | ProjectId::Gcc
                | ProjectId::Qemu
                | ProjectId::Zephyr
                | ProjectId::E2fsprogs
                | ProjectId::Llvm
                | ProjectId::BinutilsGdb
                | ProjectId::Openjdk
                | ProjectId::Cpython => {}
            }
        }
        assert_eq!(ProjectId::ALL.len(), 10);
    }

    #[test]
    fn test_name_round_trips_through_parsing() {
        for project in ProjectId::ALL {
            assert_eq!(ProjectId::from_str(project.as_str()), Ok(*project));
            assert_eq!(project.to_string(), project.as_str());
        }
    }

    #[test]
    fn test_display_name() {
        assert_eq!(ProjectId::Linux.display_name(), "Linux");
        assert_eq!(ProjectId::Sashiko.display_name(), "Sashiko");
        assert_eq!(ProjectId::Gcc.display_name(), "GCC");
        assert_eq!(ProjectId::Qemu.display_name(), "QEMU");
        assert_eq!(ProjectId::Zephyr.display_name(), "Zephyr");
        assert_eq!(ProjectId::E2fsprogs.display_name(), "e2fsprogs");
        assert_eq!(ProjectId::Llvm.display_name(), "LLVM");
        assert_eq!(ProjectId::BinutilsGdb.display_name(), "binutils-gdb");
        assert_eq!(ProjectId::Openjdk.display_name(), "OpenJDK");
        assert_eq!(ProjectId::Cpython.display_name(), "CPython");
    }

    #[test]
    fn test_openjdk_matches_only_trunk_upstream_urls() {
        assert!(ProjectId::Openjdk.matches_upstream_url("https://github.com/openjdk/jdk.git"));
        assert!(ProjectId::Openjdk.matches_upstream_url("git@github.com:openjdk/jdk.git"));
        assert!(ProjectId::Openjdk.matches_upstream_url("https://github.com/openjdk/jdk"));
        assert!(ProjectId::Openjdk.matches_upstream_url("https://git.openjdk.org/jdk"));
        assert!(ProjectId::Openjdk.matches_upstream_url("https://git.openjdk.java.net/jdk"));
        assert!(!ProjectId::Openjdk.matches_upstream_url("https://github.com/openjdk/jdk21u.git"));
        assert!(!ProjectId::Openjdk.matches_upstream_url("https://github.com/openjdk/jdk17u"));
        assert!(!ProjectId::Openjdk.matches_upstream_url("https://git.openjdk.org/jdk21u"));
        assert!(!ProjectId::Openjdk.matches_upstream_url("https://git.openjdk.java.net/jdk17u"));
        assert!(
            !ProjectId::Openjdk.matches_upstream_url("https://attacker.example/openjdk/jdk.git")
        );
        assert!(
            !ProjectId::Openjdk.matches_upstream_url("https://example.com/git.openjdk.org/jdk")
        );
        assert!(ProjectId::Openjdk.matches_upstream_url("git@git.openjdk.org:jdk.git"));
        // SCP-style userinfo is validated exactly like the scheme:// branch: an
        // empty userinfo, a second '@', or a backslash must never be accepted
        // as the trusted upstream host.
        assert!(!ProjectId::Openjdk.matches_upstream_url("@github.com:openjdk/jdk.git"));
        assert!(!ProjectId::Openjdk.matches_upstream_url("a@ b@github.com:openjdk/jdk.git"));
        assert!(
            !ProjectId::Openjdk.matches_upstream_url(r"attacker.com\@github.com:openjdk/jdk.git")
        );
        assert!(!ProjectId::Openjdk.matches_upstream_url(r"bad\user@github.com:openjdk/jdk.git"));
        assert!(!ProjectId::Openjdk.matches_upstream_url("https://github.com/openjdk/jdk/extra"));
        assert!(
            !ProjectId::Openjdk
                .matches_upstream_url("https://attacker.example?@github.com/openjdk/jdk.git")
        );
        assert!(!ProjectId::Openjdk.matches_upstream_url("file://github.com/openjdk/jdk.git"));
        assert!(!ProjectId::Openjdk.matches_upstream_url("ftp://github.com/openjdk/jdk.git"));
        assert!(!ProjectId::Openjdk.matches_upstream_url("https://github.com?x/openjdk/jdk.git"));
        assert!(
            !ProjectId::Openjdk
                .matches_upstream_url("https://attacker.example/@github.com/openjdk/jdk.git")
        );
        assert!(ProjectId::Openjdk.matches_upstream_url("https://github.com:443/openjdk/jdk.git"));
        assert!(ProjectId::Openjdk.matches_upstream_url("ssh://git@github.com/openjdk/jdk.git"));
        assert!(
            !ProjectId::Openjdk
                .matches_upstream_url("https://user@attacker.example/openjdk/jdk.git")
        );
        assert!(
            !ProjectId::Openjdk
                .matches_upstream_url(r"https://attacker.com\@github.com/openjdk/jdk.git")
        );
        assert!(
            !ProjectId::Openjdk
                .matches_upstream_url(r"https://bad\user@github.com/openjdk/jdk.git")
        );
    }

    #[test]
    fn test_cpython_matches_only_trunk_upstream_urls() {
        assert!(ProjectId::Cpython.matches_upstream_url("https://github.com/python/cpython.git"));
        assert!(ProjectId::Cpython.matches_upstream_url("git@github.com:python/cpython.git"));
        assert!(ProjectId::Cpython.matches_upstream_url("https://github.com/python/cpython"));
        assert!(
            ProjectId::Cpython.matches_upstream_url("https://github.com:443/python/cpython.git")
        );
        assert!(ProjectId::Cpython.matches_upstream_url("ssh://git@github.com/python/cpython.git"));
        assert!(
            !ProjectId::Cpython.matches_upstream_url("https://github.com/python/cpython/pull/123")
        );
        assert!(
            !ProjectId::Cpython.matches_upstream_url("https://github.com/python/cpython/extra")
        );
        assert!(!ProjectId::Cpython.matches_upstream_url("https://github.com/python/mypy.git"));
        assert!(
            !ProjectId::Cpython.matches_upstream_url("https://attacker.example/python/cpython.git")
        );
        assert!(
            !ProjectId::Cpython
                .matches_upstream_url("https://example.com/github.com/python/cpython.git")
        );
        assert!(!ProjectId::Cpython.matches_upstream_url("file://github.com/python/cpython.git"));
    }

    #[test]
    fn test_upstreams_use_network_protocols_git_allows() {
        // repo sync clones and fetches under GIT_PROTOCOL_RESTRICTIONS, and
        // a seed is fetched over the network too; anything but these schemes
        // would be refused there rather than here.
        let allowed = |url: &str| url.starts_with("https://") || url.starts_with("git://");
        for project in ProjectId::ALL {
            let upstream = project.upstream();
            assert!(allowed(upstream.url), "{project}: {}", upstream.url);
            match upstream.seed {
                Seed::None => {}
                Seed::Bundle(url) | Seed::Mirror(url) => {
                    assert!(allowed(url), "{project} seed: {url}");
                    assert_ne!(
                        url, upstream.url,
                        "{project}: a seed must not be the upstream"
                    );
                }
            }
        }
    }

    #[test]
    fn test_parsing_is_forgiving_about_case_and_padding() {
        assert_eq!(ProjectId::from_str("Linux"), Ok(ProjectId::Linux));
        assert_eq!(ProjectId::from_str("  SASHIKO "), Ok(ProjectId::Sashiko));
        assert_eq!(ProjectId::from_str("QEMU"), Ok(ProjectId::Qemu));
        assert_eq!(ProjectId::from_str("Zephyr"), Ok(ProjectId::Zephyr));
    }

    #[test]
    fn test_unknown_project_names_the_alternatives() {
        let err = ProjectId::from_str("freebsd").unwrap_err();
        assert_eq!(err, UnknownProject("freebsd".to_string()));
        let message = err.to_string();
        assert!(message.contains("freebsd"), "{message}");
        for project in ProjectId::ALL {
            assert!(message.contains(project.as_str()), "{message}");
        }
    }

    #[test]
    fn test_linux_is_the_default() {
        // An existing deployment names no project anywhere, and must keep
        // getting the kernel behaviour it has today.
        assert_eq!(ProjectId::default(), ProjectId::Linux);
    }

    #[test]
    fn test_prompt_dir_is_not_the_project_name() {
        // The vendored kernel prompts live under `kernel`, so the selector and
        // the directory genuinely differ for Linux. Asserting it keeps a later
        // "simplification" to as_str() from silently pointing at nothing.
        assert_eq!(ProjectId::Linux.prompt_dir(), "kernel");
        assert_eq!(ProjectId::Sashiko.prompt_dir(), "sashiko");
        assert_eq!(ProjectId::Qemu.prompt_dir(), "qemu");
        assert_eq!(ProjectId::Zephyr.prompt_dir(), "zephyr");
    }

    #[test]
    fn test_config_value_parses_as_lowercase_name() {
        #[derive(Debug, Deserialize)]
        struct Holder {
            kind: ProjectId,
        }
        let holder: Holder = toml::from_str("kind = \"sashiko\"").unwrap();
        assert_eq!(holder.kind, ProjectId::Sashiko);
        let holder: Holder = toml::from_str("kind = \"binutils-gdb\"").unwrap();
        assert_eq!(holder.kind, ProjectId::BinutilsGdb);
        let holder: Holder = toml::from_str("kind = \"openjdk\"").unwrap();
        assert_eq!(holder.kind, ProjectId::Openjdk);
        let holder: Holder = toml::from_str("kind = \"cpython\"").unwrap();
        assert_eq!(holder.kind, ProjectId::Cpython);
        assert!(toml::from_str::<Holder>("kind = \"freebsd\"").is_err());
    }
}
