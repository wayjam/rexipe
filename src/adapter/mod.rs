pub mod amber;
pub mod native;
pub mod raw;
pub mod script;

use crate::build_state::{resolve_build_outputs, ResolvedBuildOutput};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, ResolvedPlugin};
use crate::model::plugin_manifest::{BuildCommandSpec, BuildOutputSpec, PluginManifestError};
use crate::model::source::{expand_tilde, PluginId};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub use amber::AmberAdapter;
pub use native::NativeAdapter;
pub use raw::RawLuaAdapter;
pub use script::ScriptAdapter;

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("no adapter matched plugin '{id}' at {}", root.display())]
    NoMatchingAdapter { id: PluginId, root: PathBuf },

    #[error("explicit adapter '{adapter}' is not registered")]
    AdapterNotFound { adapter: AdapterKind },

    #[error("plugin '{id}' cannot be resolved by {adapter} adapter at {}: {reason}", root.display())]
    ResolutionFailed {
        id: PluginId,
        adapter: AdapterKind,
        root: PathBuf,
        reason: String,
    },

    #[error("invalid rex-plugin.toml for plugin '{id}': {source}")]
    ManifestInvalid {
        id: PluginId,
        #[source]
        source: PluginManifestError,
    },

    #[error("io error while inspecting plugin '{id}' at {}: {source}", path.display())]
    Io {
        id: PluginId,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

pub trait PluginAdapter: Send + Sync {
    fn kind(&self) -> AdapterKind;
    fn detect(&self, root: &Path) -> bool;
    fn resolve(
        &self,
        id: &PluginId,
        spec: &UserPluginSpec,
        root: &Path,
        data_dir: &Path,
        config_dir: &Path,
    ) -> Result<ResolvedPlugin, AdapterError>;
}

pub struct AdapterRegistry {
    adapters: Vec<Box<dyn PluginAdapter>>,
}

impl Default for AdapterRegistry {
    fn default() -> Self {
        Self {
            adapters: vec![
                Box::new(NativeAdapter),
                Box::new(AmberAdapter),
                Box::new(RawLuaAdapter),
                Box::new(ScriptAdapter),
            ],
        }
    }
}

impl AdapterRegistry {
    pub fn resolve(
        &self,
        id: &PluginId,
        spec: &UserPluginSpec,
        root: &Path,
        data_dir: &Path,
        config_dir: &Path,
    ) -> Result<ResolvedPlugin, AdapterError> {
        if let Some(explicit) = spec.adapter.explicit_kind() {
            let adapter = self
                .adapters
                .iter()
                .find(|a| a.kind() == explicit)
                .ok_or(AdapterError::AdapterNotFound { adapter: explicit })?;
            return adapter.resolve(id, spec, root, data_dir, config_dir);
        }

        for adapter in &self.adapters {
            if adapter.detect(root) {
                return adapter.resolve(id, spec, root, data_dir, config_dir);
            }
        }

        Err(AdapterError::NoMatchingAdapter {
            id: id.clone(),
            root: root.to_path_buf(),
        })
    }
}

pub(crate) fn resolve_config_file(spec: &UserPluginSpec, config_dir: &Path) -> Option<PathBuf> {
    spec.config.as_ref().map(|p| {
        let expanded = expand_tilde(p);
        if expanded.is_absolute() {
            expanded
        } else {
            config_dir.join(expanded)
        }
    })
}

pub(crate) fn effective_build_steps(
    spec: &UserPluginSpec,
    manifest_build: Option<&BuildCommandSpec>,
) -> Vec<String> {
    if spec.source.is_local() {
        return Vec::new();
    }
    match &spec.build {
        Some(user_build) => user_build.normalized_steps(),
        None => manifest_build
            .map(BuildCommandSpec::normalized_steps)
            .unwrap_or_default(),
    }
}

pub(crate) fn effective_build_outputs(
    id: &PluginId,
    adapter: AdapterKind,
    spec: &UserPluginSpec,
    root: &Path,
    data_dir: &Path,
    has_build_cmd: bool,
    manifest_outputs: &[BuildOutputSpec],
) -> Result<Vec<ResolvedBuildOutput>, AdapterError> {
    if spec.source.is_local() || !has_build_cmd {
        return Ok(Vec::new());
    }
    let (raw, field) = match spec.build_outputs.as_deref() {
        Some(user_outputs) => (user_outputs, "build_outputs"),
        None => (manifest_outputs, "build.outputs"),
    };
    resolve_build_outputs(root, data_dir, raw, field).map_err(|reason| {
        AdapterError::ResolutionFailed {
            id: id.clone(),
            adapter,
            root: root.to_path_buf(),
            reason,
        }
    })
}

pub(crate) fn module_prefix_from_entry(entry: &str) -> String {
    entry.split('.').next().unwrap_or(entry).to_string()
}

pub(crate) fn merge_deps(user_deps: &[PluginId], manifest_deps: &[PluginId]) -> Vec<PluginId> {
    let mut merged = Vec::new();
    for dep in user_deps.iter().chain(manifest_deps.iter()) {
        if !merged.contains(dep) {
            merged.push(dep.clone());
        }
    }
    merged
}

pub(crate) fn plugin_context_name(id: &PluginId, spec: &UserPluginSpec) -> String {
    match &spec.source {
        crate::model::source::PluginSource::GitHub {
            owner,
            repo,
            subdir,
        } => match subdir {
            Some(sub) => format!("{owner}/{repo}@{sub}"),
            None => format!("{owner}/{repo}"),
        },
        crate::model::source::PluginSource::Git { .. }
        | crate::model::source::PluginSource::Path { .. } => id.as_str().to_string(),
    }
}
