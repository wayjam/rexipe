use crate::adapter::{
    effective_build_cmd, merge_deps, module_prefix_from_entry, resolve_config_file, AdapterError,
    PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, ResolvedPlugin};
use crate::model::plugin_manifest::NativePluginManifest;
use crate::model::source::PluginId;
use std::fs;
use std::path::{Path, PathBuf};

pub struct NativeAdapter;

const MANIFEST_FILE: &str = "rex-plugin.toml";

fn entry_to_module_name(entry: &str, lua_paths: &[String]) -> String {
    let mut trimmed = entry.trim().trim_start_matches("./");
    for base in lua_paths {
        let prefix = format!("{}/", base.trim_end_matches('/'));
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            trimmed = rest;
            break;
        }
    }
    let without_ext = trimmed
        .strip_suffix("/init.lua")
        .or_else(|| trimmed.strip_suffix(".lua"))
        .unwrap_or(trimmed);
    without_ext.replace('/', ".")
}

impl PluginAdapter for NativeAdapter {
    fn kind(&self) -> AdapterKind {
        AdapterKind::Native
    }

    fn detect(&self, root: &Path) -> bool {
        root.join(MANIFEST_FILE).is_file()
    }

    fn resolve(
        &self,
        id: &PluginId,
        spec: &UserPluginSpec,
        root: &Path,
        data_dir: &Path,
        config_dir: &Path,
    ) -> Result<ResolvedPlugin, AdapterError> {
        let manifest_path = root.join(MANIFEST_FILE);
        let raw = fs::read_to_string(&manifest_path).map_err(|source| AdapterError::Io {
            id: id.clone(),
            path: manifest_path.clone(),
            source,
        })?;
        let manifest = NativePluginManifest::parse_toml(&raw).map_err(|source| {
            AdapterError::ManifestInvalid {
                id: id.clone(),
                source,
            }
        })?;

        let lua_paths: Vec<PathBuf> = if manifest.lua.paths.is_empty() {
            let default_src = root.join("src");
            if default_src.is_dir() {
                vec![default_src]
            } else {
                vec![root.to_path_buf()]
            }
        } else {
            manifest.lua.paths.iter().map(|p| root.join(p)).collect()
        };

        let entry = spec.main.clone().or_else(|| {
            manifest
                .lua
                .entry
                .as_deref()
                .map(|e| entry_to_module_name(e, &manifest.lua.paths))
        });

        let module_prefixes = entry
            .as_deref()
            .map(|e| vec![module_prefix_from_entry(e)])
            .unwrap_or_default();

        let event_script = manifest.events.entry.map(|e| root.join(e));
        let build_cmd = effective_build_cmd(spec, manifest.build.cmd);

        Ok(ResolvedPlugin {
            id: id.clone(),
            adapter: AdapterKind::Native,
            lua_paths,
            entry,
            module_prefixes,
            opts: spec.opts.clone(),
            config_file: resolve_config_file(spec, config_dir),
            plugin_dir: root.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            event_script,
            build_cmd,
            required_bins: manifest.requires.bins,
            deps: merge_deps(&spec.deps, &manifest.requires.plugins),
            ready: true,
        })
    }
}
