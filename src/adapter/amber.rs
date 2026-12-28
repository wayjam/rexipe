use crate::adapter::{
    effective_build_cmd, effective_build_outputs, merge_deps, module_prefix_from_entry,
    resolve_config_file, AdapterError, PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, ResolvedPlugin};
use crate::model::source::PluginId;
use std::fs;
use std::path::{Path, PathBuf};

pub struct AmberAdapter;

fn find_amber_lua_base(root: &Path) -> Option<PathBuf> {
    let rex_lua = root.join("rex").join("lua");
    if rex_lua.is_dir() {
        return Some(rex_lua);
    }
    let plain_lua = root.join("lua");
    if plain_lua.is_dir() {
        return Some(plain_lua);
    }
    None
}

fn discover_module_name(base: &Path, preferred: Option<&str>, id: &PluginId) -> Option<String> {
    if let Some(main) = preferred {
        let rel = main.replace('.', "/");
        if base.join(&rel).join("init.lua").is_file() || base.join(format!("{rel}.lua")).is_file() {
            return Some(main.to_string());
        }
        return None;
    }

    let id_str = id.as_str();
    if base.join(id_str).join("init.lua").is_file() || base.join(format!("{id_str}.lua")).is_file() {
        return Some(id_str.to_string());
    }

    let mut candidates = Vec::new();
    if let Ok(entries) = fs::read_dir(base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("init.lua").is_file() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    candidates.push(name.to_string());
                }
            } else if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("lua") {
                if let Some(stem) = path.file_stem().and_then(|n| n.to_str()) {
                    candidates.push(stem.to_string());
                }
            }
        }
    }
    candidates.sort();
    candidates.into_iter().next()
}

impl PluginAdapter for AmberAdapter {
    fn kind(&self) -> AdapterKind {
        AdapterKind::Amber
    }

    fn detect(&self, root: &Path) -> bool {
        let Some(base) = find_amber_lua_base(root) else {
            return false;
        };
        if let Ok(entries) = fs::read_dir(&base) {
            for entry in entries.flatten() {
                let p = entry.path();
                if (p.is_dir() && p.join("init.lua").is_file())
                    || (p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("lua"))
                {
                    return true;
                }
            }
        }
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
        let base = find_amber_lua_base(root).ok_or_else(|| AdapterError::ResolutionFailed {
            id: id.clone(),
            adapter: AdapterKind::Amber,
            root: root.to_path_buf(),
            reason: "neither rex/lua nor lua directory exists".to_string(),
        })?;

        let entry = discover_module_name(&base, spec.main.as_deref(), id).ok_or_else(|| {
            AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::Amber,
                root: root.to_path_buf(),
                reason: format!("no Lua module found under {}", base.display()),
            }
        })?;

        let prefix = module_prefix_from_entry(&entry);
        let build_cmd = effective_build_cmd(spec, None);
        let build_outputs = effective_build_outputs(
            id,
            AdapterKind::Amber,
            spec,
            root,
            data_dir,
            build_cmd.is_some(),
            &[],
        )?;

        Ok(ResolvedPlugin {
            id: id.clone(),
            adapter: AdapterKind::Amber,
            lua_paths: vec![base],
            entry: Some(entry),
            module_prefixes: vec![prefix],
            opts: spec.opts.clone(),
            config_file: resolve_config_file(spec, config_dir),
            plugin_dir: root.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            event_script: None,
            rex_api: None,
            blocks: Vec::new(),
            service: None,
            release_asset: None,
            release_asset_hashes: std::collections::BTreeMap::new(),
            transitive_deps: std::collections::BTreeMap::new(),
            build_cmd,
            build_outputs,
            required_bins: Vec::new(),
            deps: merge_deps(&spec.deps, &[]),
            optional: Vec::new(),
            version: None,
            ready: true,
        })
    }
}
