use crate::adapter::{
    effective_build_outputs, effective_build_steps, merge_deps, plugin_context_name,
    resolve_config_file, AdapterError, PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, InitProtocol, ResolvedPlugin};
use crate::model::source::PluginId;
use std::path::Path;

pub struct PackageAdapter;

impl PluginAdapter for PackageAdapter {
    fn kind(&self) -> AdapterKind {
        AdapterKind::RootInit
    }

    fn detect(&self, root: &Path) -> bool {
        root.join("init.lua").is_file()
    }

    fn resolve(
        &self,
        id: &PluginId,
        spec: &UserPluginSpec,
        root: &Path,
        data_dir: &Path,
        config_dir: &Path,
    ) -> Result<ResolvedPlugin, AdapterError> {
        if !root.join("init.lua").is_file() {
            return Err(AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::RootInit,
                root: root.to_path_buf(),
                reason: "adapter = \"root-init\" requires root init.lua".to_string(),
            });
        }
        let entry = format!("plugins.{id}");
        let build_steps = effective_build_steps(spec, None);
        let build_outputs = effective_build_outputs(
            id,
            AdapterKind::RootInit,
            spec,
            root,
            data_dir,
            !build_steps.is_empty(),
            &[],
        )?;

        Ok(ResolvedPlugin {
            id: id.clone(),
            name: plugin_context_name(id, spec),
            adapter: AdapterKind::RootInit,
            init: Some(spec.init.unwrap_or(InitProtocol::SetupOptions)),
            recipe_hash: None,
            lua_paths: Vec::new(),
            entry: Some(entry.clone()),
            module_prefixes: vec![entry],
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
