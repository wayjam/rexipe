use crate::adapter::{
    effective_build_outputs, effective_build_steps, merge_deps, plugin_context_name,
    resolve_config_file, AdapterError, PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, ResolvedPlugin};
use crate::model::source::PluginId;
use std::path::Path;

pub struct ScriptAdapter;

impl PluginAdapter for ScriptAdapter {
    fn kind(&self) -> AdapterKind {
        AdapterKind::Script
    }

    fn detect(&self, root: &Path) -> bool {
        root.join("bin").is_dir()
            || root.join("install.sh").is_file()
            || root.join("Makefile").is_file()
    }

    fn resolve(
        &self,
        id: &PluginId,
        spec: &UserPluginSpec,
        root: &Path,
        data_dir: &Path,
        config_dir: &Path,
    ) -> Result<ResolvedPlugin, AdapterError> {
        if !root.is_dir() {
            return Err(AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::Script,
                root: root.to_path_buf(),
                reason: "plugin root directory does not exist".to_string(),
            });
        }

        let build_steps = effective_build_steps(spec, None);
        let build_outputs = effective_build_outputs(
            id,
            AdapterKind::Script,
            spec,
            root,
            data_dir,
            !build_steps.is_empty(),
            &[],
        )?;

        Ok(ResolvedPlugin {
            id: id.clone(),
            name: plugin_context_name(id, spec),
            adapter: AdapterKind::Script,
            init: None,
            recipe_hash: None,
            lua_paths: Vec::new(),
            entry: None,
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
