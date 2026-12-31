pub mod metrics;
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

#[cfg(feature = "server")]
pub mod access;
pub mod ai;
pub mod api;
pub mod auth;
pub mod authority;
#[cfg(feature = "server")]
pub mod backfill;
pub mod baseline;
#[cfg(feature = "server")]
pub mod benchmark;
#[cfg(feature = "server")]
pub mod bug_markdown;
pub mod bugs_access;
#[cfg(feature = "server")]
pub mod compression;
pub mod db;
#[cfg(feature = "server")]
pub mod email_policy;
#[cfg(feature = "server")]
pub mod email_router;
#[cfg(feature = "server")]
pub mod email_text;
#[cfg(feature = "server")]
pub mod events;
#[cfg(feature = "server")]
pub mod fetcher;
#[cfg(feature = "server")]
pub mod forge;
pub mod git_cmd;
pub mod git_ops;
#[cfg(feature = "server")]
pub mod ingestor;
pub mod local_review;
pub mod maintainers;
#[cfg(feature = "server")]
pub mod mbox;
#[cfg(feature = "server")]
pub mod nntp;
pub mod notes;
pub mod patch;
#[cfg(feature = "server")]
pub mod patchwork;
#[cfg(feature = "server")]
pub mod prerequisites;
pub mod prior_context;
pub mod project;
#[cfg(feature = "server")]
pub mod prom_api;
pub mod prompt_bundle;
pub mod prompt_namespaces;
pub mod promql;
pub mod related_preexisting;
pub mod repo_sync;
#[cfg(feature = "server")]
pub mod reviewer;
pub mod scan;
pub mod security_eval;
#[cfg(feature = "server")]
pub mod server;
pub mod settings;
#[cfg(test)]
pub(crate) mod test_support;
pub mod threat_model;
pub mod toolbox;
pub mod utils;
pub mod worker;
pub mod workflow;
pub mod workflows;

use std::fmt;
use std::str::FromStr;

/// Default HTTP User-Agent for outbound requests that do not set their own.
pub(crate) const HTTP_USER_AGENT: &str = concat!(
    "sashiko/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/sashiko-dev/sashiko)"
);

/// Represents the current status of a patchset review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewStatus {
    /// The patchset is not yet fully received (e.g., waiting for more parts).
    Incomplete,
    /// The patchset is complete and waiting for review.
    Pending,
    /// The patchset is complete, but automatic reviews have been
    /// disabled, so this is waiting to be approved.
    AwaitingReview,
    /// The patchset is currently under AI review.
    InReview,
    /// The review process was cancelled.
    Cancelled,
    /// The review was skipped (e.g., due to configuration or filtering).
    Skipped,
    /// The review process completed successfully.
    Reviewed,
    /// The review process failed due to an error.
    Failed,
    /// The patchset failed to apply to the baseline.
    FailedToApply,
}

impl fmt::Display for ReviewStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReviewStatus::Incomplete => write!(f, "Incomplete"),
            ReviewStatus::Pending => write!(f, "Pending"),
            ReviewStatus::AwaitingReview => write!(f, "Awaiting Review"),
            ReviewStatus::InReview => write!(f, "In Review"),
            ReviewStatus::Cancelled => write!(f, "Cancelled"),
            ReviewStatus::Skipped => write!(f, "Skipped"),
            ReviewStatus::Reviewed => write!(f, "Reviewed"),
            ReviewStatus::Failed => write!(f, "Failed"),
            ReviewStatus::FailedToApply => write!(f, "Failed To Apply"),
        }
    }
}

impl FromStr for ReviewStatus {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "Incomplete" => Ok(ReviewStatus::Incomplete),
            "Pending" => Ok(ReviewStatus::Pending),
            "Awaiting Review" => Ok(ReviewStatus::AwaitingReview),
            "In Review" => Ok(ReviewStatus::InReview),
            "Cancelled" => Ok(ReviewStatus::Cancelled),
            "Skipped" => Ok(ReviewStatus::Skipped),
            "Reviewed" => Ok(ReviewStatus::Reviewed),
            "Failed" => Ok(ReviewStatus::Failed),
            "Failed To Apply" => Ok(ReviewStatus::FailedToApply),
            _ => Err(()),
        }
    }
}

impl ReviewStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReviewStatus::Incomplete => "Incomplete",
            ReviewStatus::Pending => "Pending",
            ReviewStatus::AwaitingReview => "Awaiting Review",
            ReviewStatus::InReview => "In Review",
            ReviewStatus::Cancelled => "Cancelled",
            ReviewStatus::Skipped => "Skipped",
            ReviewStatus::Reviewed => "Reviewed",
            ReviewStatus::Failed => "Failed",
            ReviewStatus::FailedToApply => "Failed To Apply",
        }
    }
}
pub mod logging;
