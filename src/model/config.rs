use crate::build_state::validate_build_output_specs;
use crate::model::ir::AdapterKind;
use crate::model::plugin_manifest::{BuildCommandSpec, BuildOutputSpec};
use crate::model::source::{
    expand_tilde, validate_branch_name, PluginId, PluginSource, VersionSpec, VersionTarget,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

fn default_schema() -> u32 {
    CONFIG_SCHEMA_VERSION
}

fn default_true() -> bool {
    true
}

fn default_opts() -> toml::Value {
    toml::Value::Table(toml::map::Map::new())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdapterPreference {
    #[default]
    Auto,
    Native,
    Amber,
    Raw,
    Script,
}

impl AdapterPreference {
    pub fn explicit_kind(self) -> Option<AdapterKind> {
        match self {
            AdapterPreference::Auto => None,
            AdapterPreference::Native => Some(AdapterKind::Native),
            AdapterPreference::Amber => Some(AdapterKind::Amber),
            AdapterPreference::Raw => Some(AdapterKind::Raw),
            AdapterPreference::Script => Some(AdapterKind::Script),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetOs {
    Macos,
    Linux,
    Freebsd,
    Windows,
}

impl TargetOs {
    pub fn current() -> Option<Self> {
        match std::env::consts::OS {
            "macos" => Some(TargetOs::Macos),
            "linux" => Some(TargetOs::Linux),
            "freebsd" => Some(TargetOs::Freebsd),
            "windows" => Some(TargetOs::Windows),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DevOverride {
    Bool(bool),
    Path(PathBuf),
}

pub const DEFAULT_HISTORY_LIMIT: usize = 200;
pub const MAX_HISTORY_LIMIT: usize = 5000;

fn default_history_limit() -> usize {
    DEFAULT_HISTORY_LIMIT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub data_dir: Option<PathBuf>,
    pub lockfile: Option<PathBuf>,
    pub dev_dir: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub auto_reload: bool,
    #[serde(default = "default_true")]
    pub ui_actions: bool,
    #[serde(default)]
    pub strict: bool,
    #[serde(default = "default_history_limit")]
    pub history_limit: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            data_dir: None,
            lockfile: None,
            dev_dir: None,
            auto_reload: true,
            ui_actions: true,
            strict: false,
            history_limit: DEFAULT_HISTORY_LIMIT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserPluginSpec {
    pub source: PluginSource,
    #[serde(default)]
    pub version: Option<VersionSpec>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub adapter: AdapterPreference,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub pin: bool,
    #[serde(default)]
    pub dev: Option<DevOverride>,
    #[serde(default)]
    pub os: Option<Vec<TargetOs>>,
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub config: Option<PathBuf>,
    #[serde(default)]
    pub build: Option<BuildCommandSpec>,
    #[serde(default)]
    pub build_outputs: Option<Vec<BuildOutputSpec>>,
    #[serde(default)]
    pub deps: Vec<PluginId>,
    #[serde(default = "default_opts")]
    pub opts: toml::Value,
}

impl UserPluginSpec {
    pub fn target(&self) -> VersionTarget {
        if let Some(branch) = &self.branch {
            VersionTarget::Branch(branch.clone())
        } else if let Some(version) = &self.version {
            VersionTarget::Version(version.clone())
        } else {
            VersionTarget::Default
        }
    }

    pub fn validate_declaration(&self) -> Result<(), String> {
        if self.version.is_some() && self.branch.is_some() {
            return Err("version and branch are mutually exclusive".to_string());
        }
        if let Some(branch) = &self.branch {
            validate_branch_name(branch).map_err(|err| err.to_string())?;
        }
        if let Some(build) = &self.build {
            build.validate("build")?;
        }
        if let Some(outputs) = &self.build_outputs {
            validate_build_output_specs(outputs, "build_outputs")?;
        }
        Ok(())
    }

    pub fn applies_to_os(&self, current: Option<TargetOs>) -> bool {
        match (&self.os, current) {
            (None, _) => true,
            (Some(list), _) if list.is_empty() => true,
            (Some(list), Some(os)) => list.contains(&os),
            (Some(_), None) => false,
        }
    }

    pub fn resolve_dev_path(
        &self,
        id: &PluginId,
        dev_dir: Option<&Path>,
    ) -> Result<Option<PathBuf>, String> {
        match &self.dev {
            None | Some(DevOverride::Bool(false)) => Ok(None),
            Some(DevOverride::Path(p)) => Ok(Some(expand_tilde(p))),
            Some(DevOverride::Bool(true)) => {
                let Some(dir) = dev_dir else {
                    return Err(format!(
                        "plugin '{id}' sets dev = true, but [settings] dev_dir is not configured"
                    ));
                };
                Ok(Some(expand_tilde(dir).join(id.as_str())))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserConfig {
    #[serde(default = "default_schema")]
    pub schema: u32,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub plugins: BTreeMap<PluginId, UserPluginSpec>,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            schema: CONFIG_SCHEMA_VERSION,
            include: Vec::new(),
            settings: Settings::default(),
            plugins: BTreeMap::new(),
        }
    }
}

impl UserConfig {
    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        let cfg: Self = toml::from_str(raw).map_err(|e| e.to_string())?;
        if cfg.schema != CONFIG_SCHEMA_VERSION {
            return Err(format!(
                "unsupported plugins.toml schema version {}, expected {}",
                cfg.schema, CONFIG_SCHEMA_VERSION
            ));
        }
        if cfg.settings.history_limit == 0 || cfg.settings.history_limit > MAX_HISTORY_LIMIT {
            return Err(format!(
                "settings.history_limit must be between 1 and {MAX_HISTORY_LIMIT}, got {}",
                cfg.settings.history_limit
            ));
        }
        for (id, spec) in &cfg.plugins {
            spec.validate_declaration()
                .map_err(|err| format!("plugin '{id}': {err}"))?;
        }
        Ok(cfg)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginFragment {
    #[serde(default = "default_schema")]
    pub schema: u32,
    #[serde(default)]
    pub plugins: BTreeMap<PluginId, UserPluginSpec>,
}

impl PluginFragment {
    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        let frag: Self = toml::from_str(raw).map_err(|e| e.to_string())?;
        if frag.schema != CONFIG_SCHEMA_VERSION {
            return Err(format!(
                "unsupported plugin fragment schema version {}, expected {}",
                frag.schema, CONFIG_SCHEMA_VERSION
            ));
        }
        for (id, spec) in &frag.plugins {
            spec.validate_declaration()
                .map_err(|err| format!("plugin '{id}': {err}"))?;
        }
        Ok(frag)
    }
}
