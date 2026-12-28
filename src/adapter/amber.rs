use crate::adapter::{
    effective_build_outputs, effective_build_steps, merge_deps, module_prefix_from_entry,
    plugin_context_name, resolve_config_file, AdapterError, PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, ResolvedPlugin};
use crate::model::source::{PluginId, PluginSource};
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
    let rex_dir = root.join("rex");
    if rex_dir.is_dir() {
        return Some(rex_dir);
    }
    None
}

fn has_lua_entry(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if (p.is_dir() && p.join("init.lua").is_file())
            || (p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("lua"))
            || (p.is_dir() && has_lua_entry(&p))
        {
            return true;
        }
    }
    false
}

fn has_module(base: &Path, name: &str) -> bool {
    let rel = name.replace('.', "/");
    base.join(format!("{rel}.lua")).is_file() || base.join(&rel).join("init.lua").is_file()
}

fn default_repo_module(spec: &UserPluginSpec) -> Option<String> {
    if spec.source.subdir().is_some() {
        return None;
    }
    let raw = match &spec.source {
        PluginSource::GitHub { repo, .. } => repo.as_str(),
        PluginSource::Git { url, .. } => url
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("")
            .trim_end_matches(".git"),
        PluginSource::Path { dir } => dir.file_name().and_then(|n| n.to_str()).unwrap_or(""),
    };
    let name = raw.strip_suffix(".rex").unwrap_or(raw);
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn discover_module_name(
    base: &Path,
    preferred: Option<&str>,
    id: &PluginId,
    spec: &UserPluginSpec,
) -> Option<String> {
    if let Some(main) = preferred {
        return has_module(base, main).then(|| main.to_string());
    }

    if let Some(repo_mod) = default_repo_module(spec) {
        if has_module(base, &repo_mod) {
            return Some(repo_mod);
        }
    }

    let id_str = id.as_str();
    if has_module(base, id_str) {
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
        has_lua_entry(&base)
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
            reason: "none of rex/lua, lua, or rex directories exist".to_string(),
        })?;

        let entry = discover_module_name(&base, spec.main.as_deref(), id, spec).ok_or_else(
            || AdapterError::ResolutionFailed {
                id: id.clone(),
                adapter: AdapterKind::Amber,
                root: root.to_path_buf(),
                reason: match spec.main.as_deref() {
                    Some(main) => format!("module '{main}' not found under {}", base.display()),
                    None => format!("no Lua module found under {}", base.display()),
                },
            },
        )?;

        let prefix = module_prefix_from_entry(&entry);
        let build_steps = effective_build_steps(spec, None);
        let build_outputs = effective_build_outputs(
            id,
            AdapterKind::Amber,
            spec,
            root,
            data_dir,
            !build_steps.is_empty(),
            &[],
        )?;

        Ok(ResolvedPlugin {
            id: id.clone(),
            name: plugin_context_name(id, spec),
            adapter: AdapterKind::Amber,
            lua_paths: vec![base],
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
