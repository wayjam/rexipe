use crate::build_state::ResolvedBuildOutput;
use crate::model::plugin_manifest::{DependencySpec, ServiceKind};
use crate::model::source::PluginId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdapterKind {
    Native,
    LuaModule,
    RootInit,
    LuaFile,
    Script,
}

impl AdapterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AdapterKind::Native => "native",
            AdapterKind::LuaModule => "lua-module",
            AdapterKind::RootInit => "root-init",
            AdapterKind::LuaFile => "lua-file",
            AdapterKind::Script => "script",
        }
    }
}

impl fmt::Display for AdapterKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InitProtocol {
    SetupOptions,
    SetupOptionsContext,
    SetupContextOptions,
    Factory,
    ExecuteOnly,
}

impl InitProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            InitProtocol::SetupOptions => "setup-options",
            InitProtocol::SetupOptionsContext => "setup-options-context",
            InitProtocol::SetupContextOptions => "setup-context-options",
            InitProtocol::Factory => "factory",
            InitProtocol::ExecuteOnly => "execute-only",
        }
    }
}

impl fmt::Display for InitProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Exactly one of `adapter` or `recipe`. Field rules follow the chosen adapter.
pub fn validate_plugin_loading(
    adapter: Option<AdapterKind>,
    recipe: Option<&str>,
    main: Option<&str>,
    entry: Option<&str>,
    init: Option<InitProtocol>,
) -> Result<(), String> {
    let recipe = recipe.map(str::trim).filter(|value| !value.is_empty());
    match (adapter, recipe) {
        (Some(_), Some(_)) => {
            return Err("adapter and recipe are mutually exclusive".to_string());
        }
        (None, None) => {
            return Err("exactly one of adapter or recipe is required".to_string());
        }
        (None, Some(_)) => {
            if entry.is_some() {
                return Err("entry is only valid for adapter = \"lua-file\"".to_string());
            }
            return Ok(());
        }
        (Some(_), None) => {}
    }
    let adapter = adapter.expect("adapter is present");
    match adapter {
        AdapterKind::Native => {
            if entry.is_some() {
                return Err("entry is only valid for adapter = \"lua-file\"".to_string());
            }
        }
        AdapterKind::LuaModule => {
            if main.map(str::trim).filter(|value| !value.is_empty()).is_none() {
                return Err("adapter = \"lua-module\" requires main".to_string());
            }
            if entry.is_some() {
                return Err("entry is only valid for adapter = \"lua-file\"".to_string());
            }
        }
        AdapterKind::RootInit => {
            if main.is_some() || entry.is_some() {
                return Err("adapter = \"root-init\" does not take main or entry".to_string());
            }
        }
        AdapterKind::LuaFile => {
            let Some(entry) = entry.map(str::trim).filter(|value| !value.is_empty()) else {
                return Err("adapter = \"lua-file\" requires entry".to_string());
            };
            if main.is_some() {
                return Err("adapter = \"lua-file\" uses entry, not main".to_string());
            }
            validate_file_entry(entry)?;
        }
        AdapterKind::Script => {
            if main.is_some() || entry.is_some() || init.is_some() {
                return Err("adapter = \"script\" does not take main, entry, or init".to_string());
            }
        }
    }
    Ok(())
}

fn validate_file_entry(entry: &str) -> Result<(), String> {
    let path = std::path::Path::new(entry);
    if path.is_absolute()
        || entry.contains('\\')
        || path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        || !entry.ends_with(".lua")
    {
        return Err(format!(
            "entry must be a relative .lua path without '..': '{entry}'"
        ));
    }
    Ok(())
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init: Option<InitProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_hash: Option<String>,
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
