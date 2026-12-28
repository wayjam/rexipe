use crate::adapter::{
    effective_build_outputs, effective_build_steps, merge_deps, module_prefix_from_entry,
    plugin_context_name, resolve_config_file, AdapterError, PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, ResolvedPlugin};
use crate::model::source::PluginId;
use std::path::Path;

pub struct RawLuaAdapter;

impl PluginAdapter for RawLuaAdapter {
    fn kind(&self) -> AdapterKind {
        AdapterKind::Raw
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
        let entry = if let Some(main) = &spec.main {
            let rel = main.replace('.', "/");
            if root.join(format!("{rel}.lua")).is_file()
                || root.join(&rel).join("init.lua").is_file()
            {
                main.clone()
            } else {
                return Err(AdapterError::ResolutionFailed {
                    id: id.clone(),
                    adapter: AdapterKind::Raw,
                    root: root.to_path_buf(),
                    reason: format!("configured main module '{main}' not found"),
                });
            }
        } else if root.join("init.lua").is_file() {
            "init".to_string()
        } else {
            return Err(AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::Raw,
                root: root.to_path_buf(),
                reason: "root init.lua not found and no main module configured".to_string(),
            });
        };

        let prefix = module_prefix_from_entry(&entry);
        let build_steps = effective_build_steps(spec, None);
        let build_outputs = effective_build_outputs(
            id,
            AdapterKind::Raw,
            spec,
            root,
            data_dir,
            !build_steps.is_empty(),
            &[],
        )?;

        Ok(ResolvedPlugin {
            id: id.clone(),
            name: plugin_context_name(id, spec),
            adapter: AdapterKind::Raw,
            lua_paths: vec![root.to_path_buf()],
            entry: Some(entry),
            module_prefixes: vec![prefix],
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
