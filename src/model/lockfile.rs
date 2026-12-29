use crate::model::ir::AdapterKind;
use crate::model::source::{PluginId, PluginSource, VersionTarget};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const LOCKFILE_SCHEMA_VERSION: u32 = 1;

fn default_schema() -> u32 {
    LOCKFILE_SCHEMA_VERSION
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPlugin {
    pub id: PluginId,
    pub source: PluginSource,
    #[serde(default)]
    pub subdir: String,
    pub adapter: AdapterKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_hash: Option<String>,
    #[serde(default)]
    pub resolved_version: String,
    pub rev: String,
    pub tree_hash: String,
    #[serde(default)]
    pub build_cmd_hash: String,
    /// Legacy advisory field retained for lockfile v1 compatibility with older readers.
    /// Local readiness is determined solely by `<data_dir>/data/<id>/build-receipt.toml`.
    #[serde(default)]
    pub built_rev: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub release_assets: BTreeMap<String, String>,
    /// Declared target used to resolve this lock entry. `None` only for legacy locks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<VersionTarget>,
}

impl LockedPlugin {
    pub(crate) fn check_loading(&self, plugin: &crate::model::ir::ResolvedPlugin) -> Result<(), crate::error::RexipeError> {
        if self.adapter != plugin.adapter || self.recipe_hash != plugin.recipe_hash {
            return Err(crate::error::RexipeError::Drift(format!(
                "adapter or recipe hash mismatch for plugin '{}'", self.id
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lockfile {
    #[serde(default = "default_schema")]
    pub schema: u32,
    #[serde(default)]
    pub plugin: Vec<LockedPlugin>,
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            schema: LOCKFILE_SCHEMA_VERSION,
            plugin: Vec::new(),
        }
    }
}

impl Lockfile {
    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        let lock: Self = toml::from_str(raw).map_err(|e| e.to_string())?;
        if lock.schema != LOCKFILE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported plugins.lock schema version {}, expected {}",
                lock.schema, LOCKFILE_SCHEMA_VERSION
            ));
        }
        Ok(lock)
    }

    pub fn to_toml_string(&self) -> Result<String, String> {
        let mut sorted = self.clone();
        sorted.plugin.sort_by(|a, b| a.id.cmp(&b.id));
        toml::to_string_pretty(&sorted).map_err(|e| e.to_string())
    }

    pub fn find(&self, id: &PluginId) -> Option<&LockedPlugin> {
        self.plugin.iter().find(|p| &p.id == id)
    }

    pub fn upsert(&mut self, entry: LockedPlugin) {
        if let Some(existing) = self.plugin.iter_mut().find(|p| p.id == entry.id) {
            *existing = entry;
        } else {
            self.plugin.push(entry);
        }
        self.plugin.sort_by(|a, b| a.id.cmp(&b.id));
    }

    pub fn remove(&mut self, id: &PluginId) -> bool {
        let before = self.plugin.len();
        self.plugin.retain(|p| &p.id != id);
        self.plugin.len() != before
    }
}
