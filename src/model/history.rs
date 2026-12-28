use crate::error::RexipeError;
use crate::model::lockfile::LockedPlugin;
use crate::model::source::{PluginId, VersionTarget};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const HISTORY_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOperation {
    Sync,
    Update,
    VersionTarget,
    Restore,
    Rollback,
    Add,
    Remove,
    ToggleFlag,
    Build,
}

impl HistoryOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Update => "update",
            Self::VersionTarget => "version_target",
            Self::Restore => "restore",
            Self::Rollback => "rollback",
            Self::Add => "add",
            Self::Remove => "remove",
            Self::ToggleFlag => "toggle_flag",
            Self::Build => "build",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOutcome {
    Committed,
    CommittedCleanupFailed,
}

impl HistoryOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::CommittedCleanupFailed => "committed_cleanup_failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclarationTargetChange {
    pub declaration: PathBuf,
    pub before: VersionTarget,
    pub after: VersionTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPluginChange {
    pub id: PluginId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_lock: Option<LockedPlugin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_lock: Option<LockedPlugin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_change: Option<DeclarationTargetChange>,
    #[serde(default)]
    pub needs_build: bool,
}

impl HistoryPluginChange {
    pub fn old_rev(&self) -> Option<&str> {
        self.old_lock.as_ref().map(|entry| entry.rev.as_str())
    }

    pub fn new_rev(&self) -> Option<&str> {
        self.new_lock.as_ref().map(|entry| entry.rev.as_str())
    }

    pub fn old_target(&self) -> Option<&VersionTarget> {
        self.declaration_change
            .as_ref()
            .map(|change| &change.before)
            .or_else(|| {
                self.old_lock
                    .as_ref()
                    .and_then(|entry| entry.target.as_ref())
            })
    }

    pub fn new_target(&self) -> Option<&VersionTarget> {
        self.declaration_change
            .as_ref()
            .map(|change| &change.after)
            .or_else(|| {
                self.new_lock
                    .as_ref()
                    .and_then(|entry| entry.target.as_ref())
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: u64,
    pub timestamp_unix: u64,
    pub operation: HistoryOperation,
    pub outcome: HistoryOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub reloaded: bool,
    pub changes: Vec<HistoryPluginChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryFile {
    pub schema: u32,
    pub next_id: u64,
    #[serde(default)]
    pub entries: Vec<HistoryEntry>,
}

impl Default for HistoryFile {
    fn default() -> Self {
        Self {
            schema: HISTORY_SCHEMA_VERSION,
            next_id: 1,
            entries: Vec::new(),
        }
    }
}

impl HistoryFile {
    pub fn parse_json(raw: &str) -> Result<Self, String> {
        let parsed: Self = serde_json::from_str(raw).map_err(|err| err.to_string())?;
        if parsed.schema != HISTORY_SCHEMA_VERSION {
            return Err(format!(
                "unsupported history schema version {}, expected {}",
                parsed.schema, HISTORY_SCHEMA_VERSION
            ));
        }
        let max_id = parsed
            .entries
            .iter()
            .map(|entry| entry.id)
            .max()
            .unwrap_or(0);
        if parsed.next_id <= max_id {
            return Err(format!(
                "invalid history next_id {} (must exceed max entry id {max_id})",
                parsed.next_id
            ));
        }
        Ok(parsed)
    }

    pub fn to_json_string(&self) -> Result<String, RexipeError> {
        serde_json::to_string_pretty(self)
            .map_err(|err| RexipeError::Runtime(format!("failed to serialize history: {err}")))
    }

    pub fn append(&mut self, mut entry: HistoryEntry, limit: usize) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        entry.id = id;
        self.entries.push(entry);
        let keep = limit.max(1);
        if self.entries.len() > keep {
            let excess = self.entries.len() - keep;
            self.entries.drain(..excess);
        }
        id
    }
}
