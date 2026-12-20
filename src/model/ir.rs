use crate::model::source::PluginId;
use serde::{Deserialize, Serialize};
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

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedPlugin {
    pub id: PluginId,
    pub adapter: AdapterKind,
    pub lua_paths: Vec<PathBuf>,
    pub entry: Option<String>,
    pub module_prefixes: Vec<String>,
    pub opts: toml::Value,
    pub config_file: Option<PathBuf>,
    pub plugin_dir: PathBuf,
    pub data_dir: PathBuf,
    pub event_script: Option<PathBuf>,
    pub build_cmd: Option<String>,
    pub required_bins: Vec<String>,
    pub deps: Vec<PluginId>,
    pub ready: bool,
}
