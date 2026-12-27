use crate::model::source::{home_dir, PluginId, PluginSource};
use crate::service::{current_unit_path, is_service_active};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub owner: DaemonOwner,
    pub state: DaemonState,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonOwner {
    Rexipe,
    External,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    Running,
    Stopped,
    NotConfigured,
    Unknown,
}

pub(super) fn daemon_status(
    id: &PluginId,
    source: &PluginSource,
    managed: bool,
) -> Option<DaemonStatus> {
    if managed {
        let installed = current_unit_path(id)
            .ok()
            .and_then(|path| path.try_exists().ok());
        let state = match (is_service_active(id), installed) {
            (Some(true), _) => DaemonState::Running,
            (Some(false), Some(true)) => DaemonState::Stopped,
            (_, Some(false)) => DaemonState::NotConfigured,
            _ => DaemonState::Unknown,
        };
        return Some(DaemonStatus {
            owner: DaemonOwner::Rexipe,
            state,
        });
    }
    if source.subdir().is_some() {
        return None;
    }
    let is_rexume = match source {
        PluginSource::GitHub { owner, repo, .. } => {
            owner.eq_ignore_ascii_case("Entwining") && repo.eq_ignore_ascii_case("rexume")
        }
        PluginSource::Git { url, .. } => [
            "https://github.com/",
            "git@github.com:",
            "ssh://git@github.com/",
        ]
        .iter()
        .filter_map(|prefix| url.strip_prefix(prefix))
        .any(|repo| {
            let repo = repo.trim_end_matches('/');
            repo.strip_suffix(".git")
                .unwrap_or(repo)
                .eq_ignore_ascii_case("Entwining/rexume")
        }),
        PluginSource::Path { .. } => false,
    };
    is_rexume.then(|| DaemonStatus {
        owner: DaemonOwner::External,
        state: rexume_state(),
    })
}

#[cfg(unix)]
fn rexume_state() -> DaemonState {
    use std::fs::{File, TryLockError};
    use std::io::ErrorKind;

    let Some(home) = home_dir() else {
        return DaemonState::Unknown;
    };
    let lock = match File::open(home.join(".local/state/rexume/daemon.lock")) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return DaemonState::NotConfigured,
        Err(_) => return DaemonState::Unknown,
    };
    // Rexume holds an exclusive lock for the lifetime of its daemon.
    match lock.try_lock_shared() {
        Ok(()) => DaemonState::Stopped,
        Err(TryLockError::WouldBlock) => DaemonState::Running,
        Err(TryLockError::Error(_)) => DaemonState::Unknown,
    }
}

#[cfg(not(unix))]
fn rexume_state() -> DaemonState {
    DaemonState::Unknown
}
