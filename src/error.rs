use crate::adapter::AdapterError;
use crate::deps::DepsError;
use crate::git::GitError;
use crate::model::source::SourceError;
use std::path::PathBuf;
use thiserror::Error;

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
}

impl RexipeError {
    pub fn exit_code(&self) -> i32 {
        match self {
            RexipeError::Config(_)
            | RexipeError::Drift(_)
            | RexipeError::Source(_)
            | RexipeError::Deps(_) => 3,
            RexipeError::Adapter(_)
            | RexipeError::Git(_)
            | RexipeError::Io { .. }
            | RexipeError::Runtime(_) => 1,
        }
    }
}
