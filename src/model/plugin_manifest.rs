use crate::build_state::validate_build_output_specs;
use crate::model::ir::{validate_plugin_loading, AdapterKind, InitProtocol};
use crate::model::source::{PluginId, PluginSource, VersionSpec};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

pub const PLUGIN_MANIFEST_SCHEMA_VERSION: u32 = 1;

fn default_schema() -> u32 {
    PLUGIN_MANIFEST_SCHEMA_VERSION
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Error)]
pub enum PluginManifestError {
    #[error("toml parse error: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("unsupported rexipe.toml schema {0}, expected {PLUGIN_MANIFEST_SCHEMA_VERSION}")]
    UnsupportedSchema(u32),

    #[error("plugin name cannot be empty")]
    EmptyName,

    #[error("invalid build output declaration: {0}")]
    InvalidBuildOutput(String),

    #[error("invalid build command declaration: {0}")]
    InvalidBuildCommand(String),

    #[error("invalid dependency '{id}': {reason}")]
    InvalidDependency { id: String, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LuaSection {
    pub entry: Option<String>,
    #[serde(default)]
    pub init: Option<InitProtocol>,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EventsSection {
    pub entry: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RequiresSection {
    #[serde(default)]
    pub bins: Vec<String>,
    #[serde(default)]
    pub plugins: Vec<PluginId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OptionalSection {
    #[serde(default)]
    pub plugins: Vec<PluginId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildOutputKind {
    #[default]
    File,
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuildOutputSpec {
    pub path: String,
    #[serde(default)]
    pub kind: BuildOutputKind,
}

impl BuildOutputSpec {
    pub fn file(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: BuildOutputKind::File,
        }
    }

    pub fn dir(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: BuildOutputKind::Dir,
        }
    }
}

impl<'de> Deserialize<'de> for BuildOutputSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct TableSpec {
            path: String,
            #[serde(default)]
            kind: Option<BuildOutputKind>,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawSpec {
            Path(String),
            Table(TableSpec),
        }

        match RawSpec::deserialize(deserializer)? {
            RawSpec::Path(path) => {
                let kind = if path.trim().ends_with('/') {
                    BuildOutputKind::Dir
                } else {
                    BuildOutputKind::File
                };
                Ok(Self { path, kind })
            }
            RawSpec::Table(table) => {
                let kind = table.kind.unwrap_or_else(|| {
                    if table.path.trim().ends_with('/') {
                        BuildOutputKind::Dir
                    } else {
                        BuildOutputKind::File
                    }
                });
                Ok(Self {
                    path: table.path,
                    kind,
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BuildCommandSpec {
    Single(String),
    Steps(Vec<String>),
}

impl BuildCommandSpec {
    pub fn validate(&self, field: &str) -> Result<(), String> {
        match self {
            Self::Single(cmd) => {
                if cmd.contains('\0') {
                    return Err(format!("{field} cannot contain NUL bytes"));
                }
                Ok(())
            }
            Self::Steps(steps) => {
                if steps.is_empty() {
                    return Err(format!(
                        "{field} array cannot be empty; omit {field} or set {field} = \"\" to disable"
                    ));
                }
                for (idx, step) in steps.iter().enumerate() {
                    if step.contains('\0') {
                        return Err(format!("{field}[{idx}] cannot contain NUL bytes"));
                    }
                    if step.trim().is_empty() {
                        return Err(format!("{field}[{idx}] cannot be empty"));
                    }
                }
                Ok(())
            }
        }
    }

    pub fn normalized_steps(&self) -> Vec<String> {
        match self {
            Self::Single(cmd) => {
                let trimmed = cmd.trim();
                if trimmed.is_empty() {
                    Vec::new()
                } else {
                    vec![trimmed.to_string()]
                }
            }
            Self::Steps(steps) => steps
                .iter()
                .map(|step| step.trim().to_string())
                .filter(|step| !step.is_empty())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BuildSection {
    pub cmd: Option<BuildCommandSpec>,
    #[serde(default)]
    pub outputs: Vec<BuildOutputSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlockKind {
    Lua,
    Binary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockSpec {
    pub name: Option<String>,
    pub kind: Option<BlockKind>,
    pub flavor: Option<String>,
    pub script: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for BlockSpec {
    fn default() -> Self {
        Self {
            name: None,
            kind: None,
            flavor: None,
            script: None,
            command: Vec::new(),
            env: BTreeMap::new(),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceKind {
    RexScript,
    Process,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServiceSection {
    pub kind: Option<ServiceKind>,
    pub entry: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetSpec {
    pub url: String,
    pub sha256: String,
    pub dest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReleaseSection {
    #[serde(default)]
    pub assets: BTreeMap<String, ReleaseAssetSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencySpec {
    pub source: PluginSource,
    #[serde(default)]
    pub version: Option<VersionSpec>,
    #[serde(default)]
    pub adapter: Option<AdapterKind>,
    #[serde(default)]
    pub recipe: Option<String>,
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub init: Option<InitProtocol>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativePluginManifest {
    #[serde(default = "default_schema")]
    pub schema: u32,
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub rex_api: Option<String>,
    #[serde(default)]
    pub lua: LuaSection,
    #[serde(default)]
    pub events: EventsSection,
    #[serde(default)]
    pub requires: RequiresSection,
    #[serde(default)]
    pub optional: OptionalSection,
    #[serde(default)]
    pub build: BuildSection,
    #[serde(default)]
    pub blocks: Vec<BlockSpec>,
    #[serde(default)]
    pub service: Option<ServiceSection>,
    #[serde(default)]
    pub release: ReleaseSection,
    #[serde(default)]
    pub dependencies: BTreeMap<PluginId, DependencySpec>,
}

impl NativePluginManifest {
    pub fn parse_toml(raw: &str) -> Result<Self, PluginManifestError> {
        let manifest: Self = toml::from_str(raw)?;
        if manifest.schema != PLUGIN_MANIFEST_SCHEMA_VERSION {
            return Err(PluginManifestError::UnsupportedSchema(manifest.schema));
        }
        if manifest.name.trim().is_empty() {
            return Err(PluginManifestError::EmptyName);
        }
        if let Some(cmd) = &manifest.build.cmd {
            cmd.validate("build.cmd")
                .map_err(PluginManifestError::InvalidBuildCommand)?;
        }
        validate_build_output_specs(&manifest.build.outputs, "build.outputs")
            .map_err(PluginManifestError::InvalidBuildOutput)?;
        for (id, dep) in &manifest.dependencies {
            validate_plugin_loading(
                dep.adapter,
                dep.recipe.as_deref(),
                dep.main.as_deref(),
                dep.entry.as_deref(),
                dep.init,
            )
            .map_err(|reason| PluginManifestError::InvalidDependency {
                id: id.to_string(),
                reason,
            })?;
        }
        Ok(manifest)
    }
}
