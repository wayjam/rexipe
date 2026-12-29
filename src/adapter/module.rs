use crate::adapter::{
    effective_build_outputs, effective_build_steps, merge_deps, module_prefix_from_entry,
    plugin_context_name, resolve_config_file, AdapterError, PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, InitProtocol, ResolvedPlugin};
use crate::model::source::PluginId;
use std::path::{Path, PathBuf};

pub struct ModuleAdapter;

fn find_module_lua_base(root: &Path) -> Option<PathBuf> {
    let rex_lua = root.join("rex").join("lua");
    if rex_lua.is_dir() {
        return Some(rex_lua);
    }
    let plain_lua = root.join("lua");
    if plain_lua.is_dir() {
        return Some(plain_lua);
    }
    let rex_dir = root.join("rex");
    if rex_dir.is_dir() {
        return Some(rex_dir);
    }
    None
}

fn has_module(base: &Path, name: &str) -> bool {
    let rel = name.replace('.', "/");
    base.join(format!("{rel}.lua")).is_file() || base.join(&rel).join("init.lua").is_file()
}

impl PluginAdapter for ModuleAdapter {
    fn kind(&self) -> AdapterKind {
        AdapterKind::LuaModule
    }

    fn detect(&self, root: &Path) -> bool {
        find_module_lua_base(root).is_some()
    }

    fn resolve(
        &self,
        id: &PluginId,
        spec: &UserPluginSpec,
        root: &Path,
        data_dir: &Path,
        config_dir: &Path,
    ) -> Result<ResolvedPlugin, AdapterError> {
        let main = spec
            .main
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::LuaModule,
                root: root.to_path_buf(),
                reason: "adapter = \"lua-module\" requires main".to_string(),
            })?;
        let base = find_module_lua_base(root).ok_or_else(|| AdapterError::ResolutionFailed {
            id: id.clone(),
            adapter: AdapterKind::LuaModule,
            root: root.to_path_buf(),
            reason: "none of rex/lua, lua, or rex directories exist".to_string(),
        })?;
        if !has_module(&base, main) {
            return Err(AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::LuaModule,
                root: root.to_path_buf(),
                reason: format!("module '{main}' not found under {}", base.display()),
            });
        }

        let prefix = module_prefix_from_entry(main);
        let build_steps = effective_build_steps(spec, None);
        let build_outputs = effective_build_outputs(
            id,
            AdapterKind::LuaModule,
            spec,
            root,
            data_dir,
            !build_steps.is_empty(),
            &[],
        )?;

        Ok(ResolvedPlugin {
            id: id.clone(),
            name: plugin_context_name(id, spec),
            adapter: AdapterKind::LuaModule,
            init: Some(spec.init.unwrap_or(InitProtocol::SetupOptionsContext)),
            recipe_hash: None,
            lua_paths: vec![base],
            entry: Some(main.to_string()),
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
