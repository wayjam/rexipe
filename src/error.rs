use crate::adapter::AdapterError;
use crate::deps::DepsError;
use crate::git::GitError;
use crate::model::source::SourceError;
use serde::Serialize;
use std::fmt;
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackStatus {
    /// No local changes were recorded, so the original error stands alone.
    NotNeeded,
    /// Every recorded file and git checkout change was restored.
    Restored,
    /// At least one restore step failed; local state may be partially restored.
    Incomplete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RollbackOutcome {
    pub status: RollbackStatus,
    pub files_restored: Vec<PathBuf>,
    pub checkouts_restored: Vec<PathBuf>,
    pub errors: Vec<String>,
}

#[derive(Debug)]
pub struct RolledBackError {
    pub cause: Box<RexipeError>,
    pub outcome: RollbackOutcome,
}

impl fmt::Display for RolledBackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.outcome.status {
            RollbackStatus::Restored => {
                write!(f, "{} (rolled back previous generation)", self.cause)
            }
            RollbackStatus::Incomplete => {
                write!(
                    f,
                    "{} (rollback failed: {})",
                    self.cause,
                    self.outcome.errors.join("; ")
                )
            }
            RollbackStatus::NotNeeded => write!(f, "{}", self.cause),
        }
    }
}

impl std::error::Error for RolledBackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CleanupFailure {
    pub id: String,
    pub operation: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostCommitFailure {
    pub operation: String,
    pub failures: Vec<CleanupFailure>,
}

impl fmt::Display for PostCommitFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let details = self
            .failures
            .iter()
            .map(|failure| {
                format!(
                    "{} '{}': {}",
                    failure.operation, failure.id, failure.message
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        write!(
            f,
            "transaction committed, but post-commit cleanup failed during {}: {}",
            self.operation, details
        )
    }
}

impl std::error::Error for PostCommitFailure {}

#[derive(Debug, Error)]
pub enum RexipeError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("validation or lockfile drift: {0}")]
    Drift(String),

    #[error("invalid source or plugin id: {0}")]
    Source(#[from] SourceError),

    #[error("dependency error: {0}")]
    Deps(#[from] DepsError),

    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),

    #[error("git error: {0}")]
    Git(#[from] GitError),

    #[error("io error at {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("runtime error: {0}")]
    Runtime(String),

    #[error("build plan changed: expected {expected}, got {actual}; re-run 'rexipe build --plan' to inspect")]
    PlanChanged { expected: String, actual: String },

    #[error("{0}")]
    RolledBack(#[source] Box<RolledBackError>),

    #[error("{0}")]
    PostCommit(#[source] Box<PostCommitFailure>),
}

impl RexipeError {
    pub fn rollback_outcome(&self) -> Option<&RollbackOutcome> {
        match self {
            RexipeError::RolledBack(err) => Some(&err.outcome),
            _ => None,
        }
    }

    pub fn post_commit_failure(&self) -> Option<&PostCommitFailure> {
        match self {
            RexipeError::PostCommit(failure) => Some(failure.as_ref()),
            _ => None,
        }
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            RexipeError::Config(_)
            | RexipeError::Drift(_)
            | RexipeError::Source(_)
            | RexipeError::Deps(_)
            | RexipeError::PlanChanged { .. } => 3,
            RexipeError::Adapter(_)
            | RexipeError::Git(_)
            | RexipeError::Io { .. }
            | RexipeError::Runtime(_) => 1,
            RexipeError::RolledBack(err) => match err.outcome.status {
                RollbackStatus::Incomplete => 1,
                _ => err.cause.exit_code(),
            },
            RexipeError::PostCommit(_) => 1,
        }
    }
}
