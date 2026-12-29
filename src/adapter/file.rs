use crate::adapter::{
    effective_build_outputs, effective_build_steps, merge_deps, plugin_context_name,
    resolve_config_file, AdapterError, PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, ResolvedPlugin};
use crate::model::source::PluginId;
use std::path::{Component, Path};

pub struct FileAdapter;

impl PluginAdapter for FileAdapter {
    fn kind(&self) -> AdapterKind {
        AdapterKind::LuaFile
    }

    fn detect(&self, _root: &Path) -> bool {
        false
    }

    fn resolve(
        &self,
        id: &PluginId,
        spec: &UserPluginSpec,
        root: &Path,
        data_dir: &Path,
        config_dir: &Path,
    ) -> Result<ResolvedPlugin, AdapterError> {
        let entry = spec
            .entry
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::LuaFile,
                root: root.to_path_buf(),
                reason: "adapter = \"lua-file\" requires entry".to_string(),
            })?;
        let path = Path::new(entry);
        if path.is_absolute()
            || entry.contains('\\')
            || path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            || !entry.ends_with(".lua")
        {
            return Err(AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::LuaFile,
                root: root.to_path_buf(),
                reason: format!("entry must be a relative .lua path without '..': '{entry}'"),
            });
        }
        if !root.join(entry).is_file() {
            return Err(AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::LuaFile,
                root: root.to_path_buf(),
                reason: format!("entry '{entry}' not found"),
            });
        }

        let build_steps = effective_build_steps(spec, None);
        let build_outputs = effective_build_outputs(
            id,
            AdapterKind::LuaFile,
            spec,
            root,
            data_dir,
            !build_steps.is_empty(),
            &[],
        )?;

        Ok(ResolvedPlugin {
            id: id.clone(),
            name: plugin_context_name(id, spec),
            adapter: AdapterKind::LuaFile,
            init: spec.init,
            recipe_hash: None,
            lua_paths: vec![root.to_path_buf()],
            entry: Some(entry.to_string()),
            module_prefixes: Vec::new(),
            opts: spec.opts.clone(),
            config_file: resolve_config_file(spec, config_dir),
            checkout_dir: root.to_path_buf(),
            plugin_dir: root.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            commit: None,
            event_script: None,
            rex_api: None,
            blocks: Vec::new(),
            service: None,
            release_asset: None,
            release_asset_hashes: std::collections::BTreeMap::new(),
            transitive_deps: std::collections::BTreeMap::new(),
            build_steps,
            build_outputs,
            required_bins: Vec::new(),
            deps: merge_deps(&spec.deps, &[]),
            optional: Vec::new(),
            version: None,
            ready: true,
        })
    }
}
