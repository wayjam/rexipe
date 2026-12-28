use crate::build_state::ResolvedBuildOutput;
use crate::model::plugin_manifest::{DependencySpec, ServiceKind};
use crate::model::source::PluginId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdapterKind {
    Native,
    Amber,
    Raw,
    Script,
}

impl AdapterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AdapterKind::Native => "native",
            AdapterKind::Amber => "amber",
            AdapterKind::Raw => "raw",
            AdapterKind::Script => "script",
        }
    }
}

impl fmt::Display for AdapterKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum BlockRuntime {
    Lua {
        script: PathBuf,
    },
    Binary {
        command: Vec<String>,
        env: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedBlock {
    pub name: String,
    pub flavor: Option<String>,
    pub runtime: BlockRuntime,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedService {
    pub kind: ServiceKind,
    pub command: Vec<String>,
    pub working_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedReleaseAsset {
    pub url: String,
    pub sha256: String,
    pub dest: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedPlugin {
    pub id: PluginId,
    pub name: String,
    pub adapter: AdapterKind,
    pub lua_paths: Vec<PathBuf>,
    pub entry: Option<String>,
    pub module_prefixes: Vec<String>,
    pub opts: toml::Value,
    pub config_file: Option<PathBuf>,
    pub checkout_dir: PathBuf,
    pub plugin_dir: PathBuf,
    pub data_dir: PathBuf,
    pub commit: Option<String>,
    pub event_script: Option<PathBuf>,
    pub rex_api: Option<String>,
    pub blocks: Vec<ResolvedBlock>,
    pub service: Option<ResolvedService>,
    pub release_asset: Option<ResolvedReleaseAsset>,
    pub release_asset_hashes: BTreeMap<String, String>,
    pub transitive_deps: BTreeMap<PluginId, DependencySpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_steps: Vec<String>,
    pub build_outputs: Vec<ResolvedBuildOutput>,
    pub required_bins: Vec<String>,
    pub deps: Vec<PluginId>,
    pub optional: Vec<PluginId>,
    pub version: Option<String>,
    pub ready: bool,
}

impl ResolvedPlugin {
    pub fn build_steps(&self) -> &[String] {
        &self.build_steps
    }

    pub fn has_build(&self) -> bool {
        !self.build_steps.is_empty()
    }
}
