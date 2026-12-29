use crate::adapter::{
    effective_build_outputs, effective_build_steps, merge_deps, module_prefix_from_entry,
    plugin_context_name, resolve_config_file, AdapterError, PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{
    AdapterKind, BlockRuntime, ResolvedBlock, ResolvedPlugin, ResolvedReleaseAsset,
    ResolvedService,
};
use crate::model::plugin_manifest::{BlockKind, NativePluginManifest, ServiceKind};
use crate::model::source::PluginId;
use crate::release::{current_platform_key, normalize_sha256, validate_asset_url};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub struct NativeAdapter;

const MANIFEST_FILE: &str = "rexipe.toml";

fn resolve_plugin_path(
    root: &Path,
    data_dir: &Path,
    raw: &str,
    field: &str,
    id: &PluginId,
) -> Result<PathBuf, AdapterError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AdapterError::ResolutionFailed {
            id: id.clone(),
            adapter: AdapterKind::Native,
            root: root.to_path_buf(),
            reason: format!("{field} cannot be empty"),
        });
    }
    let (base, rel_str) = if let Some(rest) = trimmed.strip_prefix("$BIN_DIR/") {
        (data_dir.join("bin"), rest)
    } else if let Some(rest) = trimmed.strip_prefix("$DATA_DIR/") {
        (data_dir.to_path_buf(), rest)
    } else {
        (root.to_path_buf(), trimmed)
    };
    let path = Path::new(rel_str);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(AdapterError::ResolutionFailed {
            id: id.clone(),
            adapter: AdapterKind::Native,
            root: root.to_path_buf(),
            reason: format!("{field} cannot contain '..': '{trimmed}'"),
        });
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(base.join(path))
    }
}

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
        let (manifest, recipe_hash) = if let Some(reference) = spec.recipe.as_deref() {
            let (manifest, hash) = crate::recipe::load(reference, config_dir).map_err(|reason| {
                AdapterError::ResolutionFailed {
                    id: id.clone(),
                    adapter: AdapterKind::Native,
                    root: root.to_path_buf(),
                    reason,
                }
            })?;
            (manifest, Some(hash))
        } else {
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
            (manifest, None)
        };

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
        let init = spec.init.or(manifest.lua.init);

        let module_prefixes = entry
            .as_deref()
            .map(|e| vec![module_prefix_from_entry(e)])
            .unwrap_or_default();

        let event_script = manifest
            .events
            .entry
            .as_deref()
            .map(|e| resolve_plugin_path(root, data_dir, e, "events.entry", id))
            .transpose()?;

        let block_count = manifest.blocks.len();
        let mut seen_block_names = BTreeSet::new();
        let mut blocks = Vec::with_capacity(block_count);
        for (idx, block) in manifest.blocks.into_iter().enumerate() {
            let name = match block.name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                Some(n) => n,
                None if block_count == 1 => id.as_str().to_string(),
                None => {
                    return Err(AdapterError::ResolutionFailed {
                        id: id.clone(),
                        adapter: AdapterKind::Native,
                        root: root.to_path_buf(),
                        reason: format!("blocks[{idx}].name is required when declaring multiple blocks"),
                    });
                }
            };
            if !seen_block_names.insert(name.clone()) {
                return Err(AdapterError::ResolutionFailed {
                    id: id.clone(),
                    adapter: AdapterKind::Native,
                    root: root.to_path_buf(),
                    reason: format!("duplicate block name '{name}'"),
                });
            }
            let flavor = block
                .flavor
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let kind = match block.kind {
                Some(k) => k,
                None if block.script.is_some() && block.command.is_empty() => BlockKind::Lua,
                None if !block.command.is_empty() && block.script.is_none() => BlockKind::Binary,
                None => {
                    return Err(AdapterError::ResolutionFailed {
                        id: id.clone(),
                        adapter: AdapterKind::Native,
                        root: root.to_path_buf(),
                        reason: format!(
                            "blocks[{idx}] ('{name}') must specify either script (lua) or command (binary)"
                        ),
                    });
                }
            };
            let runtime = match kind {
                BlockKind::Lua => {
                    if !block.command.is_empty() {
                        return Err(AdapterError::ResolutionFailed {
                            id: id.clone(),
                            adapter: AdapterKind::Native,
                            root: root.to_path_buf(),
                            reason: format!(
                                "blocks[{idx}] ('{name}') with kind = \"lua\" cannot set command"
                            ),
                        });
                    }
                    let script_raw = block.script.as_deref().ok_or_else(|| {
                        AdapterError::ResolutionFailed {
                            id: id.clone(),
                            adapter: AdapterKind::Native,
                            root: root.to_path_buf(),
                            reason: format!(
                                "blocks[{idx}] ('{name}') with kind = \"lua\" requires script"
                            ),
                        }
                    })?;
                    let script = resolve_plugin_path(
                        root,
                        data_dir,
                        script_raw,
                        &format!("blocks[{idx}].script"),
                        id,
                    )?;
                    if !script.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_suffix(".lua"))
                        .is_some_and(|stem| !stem.is_empty() && !stem.contains(['.', '\\']))
                        || script.to_string_lossy().contains([';', '?'])
                    {
                        return Err(AdapterError::ResolutionFailed {
                            id: id.clone(), adapter: AdapterKind::Native, root: root.to_path_buf(),
                            reason: format!("blocks[{idx}].script must resolve to a Rex module file such as blocks/panel.lua"),
                        });
                    }
                    BlockRuntime::Lua { script }
                }
                BlockKind::Binary => {
                    if block.script.is_some() {
                        return Err(AdapterError::ResolutionFailed {
                            id: id.clone(),
                            adapter: AdapterKind::Native,
                            root: root.to_path_buf(),
                            reason: format!(
                                "blocks[{idx}] ('{name}') with kind = \"binary\" cannot set script"
                            ),
                        });
                    }
                    if block.command.is_empty() {
                        return Err(AdapterError::ResolutionFailed {
                            id: id.clone(),
                            adapter: AdapterKind::Native,
                            root: root.to_path_buf(),
                            reason: format!(
                                "blocks[{idx}] ('{name}') with kind = \"binary\" requires non-empty command"
                            ),
                        });
                    }
                    let mut command = Vec::with_capacity(block.command.len());
                    let exe = resolve_plugin_path(
                        root,
                        data_dir,
                        &block.command[0],
                        &format!("blocks[{idx}].command[0]"),
                        id,
                    )?;
                    command.push(exe.to_string_lossy().into_owned());
                    command.extend(block.command.into_iter().skip(1));
                    BlockRuntime::Binary {
                        command,
                        env: block.env,
                    }
                }
            };
            blocks.push(ResolvedBlock {
                name,
                flavor,
                runtime,
                enabled: block.enabled,
            });
        }

        let service = match manifest.service {
            Some(svc) => {
                let kind = match svc.kind {
                    Some(k) => k,
                    None if !svc.command.is_empty() => ServiceKind::Process,
                    None if svc.entry.is_some() => ServiceKind::RexScript,
                    None => {
                        return Err(AdapterError::ResolutionFailed {
                            id: id.clone(),
                            adapter: AdapterKind::Native,
                            root: root.to_path_buf(),
                            reason: "service must specify either entry or command".to_string(),
                        });
                    }
                };
                let command = match kind {
                    ServiceKind::RexScript => {
                        let entry_raw = svc.entry.as_deref().ok_or_else(|| {
                            AdapterError::ResolutionFailed {
                                id: id.clone(),
                                adapter: AdapterKind::Native,
                                root: root.to_path_buf(),
                                reason: "service.entry is required for kind = \"rex-script\""
                                    .to_string(),
                            }
                        })?;
                        let abs_entry =
                            resolve_plugin_path(root, data_dir, entry_raw, "service.entry", id)?;
                        vec![
                            "rex".to_string(),
                            "do".to_string(),
                            abs_entry.to_string_lossy().into_owned(),
                            "--all".to_string(),
                        ]
                    }
                    ServiceKind::Process => {
                        if svc.command.is_empty() {
                            return Err(AdapterError::ResolutionFailed {
                                id: id.clone(),
                                adapter: AdapterKind::Native,
                                root: root.to_path_buf(),
                                reason: "service.command is required for kind = \"process\""
                                    .to_string(),
                            });
                        }
                        let mut cmd = Vec::with_capacity(svc.command.len());
                        let first = &svc.command[0];
                        let resolved_first = if first.contains('/') || first.contains('\\') {
                            resolve_plugin_path(root, data_dir, first, "service.command[0]", id)?
                                .to_string_lossy()
                                .into_owned()
                        } else {
                            let candidate = root.join(first);
                            if candidate.is_file() {
                                candidate.to_string_lossy().into_owned()
                            } else {
                                first.clone()
                            }
                        };
                        cmd.push(resolved_first);
                        cmd.extend(svc.command.into_iter().skip(1));
                        cmd
                    }
                };
                let description = svc
                    .description
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("rexipe service for {id}"));
                Some(ResolvedService {
                    kind,
                    command,
                    working_dir: root.to_path_buf(),
                    env: svc.env,
                    description,
                })
            }
            None => event_script.as_ref().map(|script_path| ResolvedService {
                kind: ServiceKind::RexScript,
                command: vec![
                    "rex".to_string(),
                    "do".to_string(),
                    script_path.to_string_lossy().into_owned(),
                    "--all".to_string(),
                ],
                working_dir: root.to_path_buf(),
                env: BTreeMap::new(),
                description: format!("rexipe event service for {id}"),
            }),
        };

        let mut release_asset_hashes = BTreeMap::new();
        for (plat, asset) in &manifest.release.assets {
            let norm = normalize_sha256(&asset.sha256).map_err(|reason| {
                AdapterError::ResolutionFailed {
                    id: id.clone(),
                    adapter: AdapterKind::Native,
                    root: root.to_path_buf(),
                    reason,
                }
            })?;
            release_asset_hashes.insert(plat.clone(), format!("sha256:{norm}"));
        }

        let platform = current_platform_key();
        let release_asset = match manifest.release.assets.get(&platform) {
            Some(asset) => {
                validate_asset_url(&asset.url).map_err(|reason| {
                    AdapterError::ResolutionFailed {
                        id: id.clone(),
                        adapter: AdapterKind::Native,
                        root: root.to_path_buf(),
                        reason,
                    }
                })?;
                let sha256 = normalize_sha256(&asset.sha256).map_err(|reason| {
                    AdapterError::ResolutionFailed {
                        id: id.clone(),
                        adapter: AdapterKind::Native,
                        root: root.to_path_buf(),
                        reason,
                    }
                })?;
                let dest_path = Path::new(asset.dest.trim());
                if asset.dest.trim().is_empty()
                    || dest_path.is_absolute()
                    || dest_path
                        .components()
                        .any(|c| matches!(c, Component::ParentDir))
                {
                    return Err(AdapterError::ResolutionFailed {
                        id: id.clone(),
                        adapter: AdapterKind::Native,
                        root: root.to_path_buf(),
                        reason: format!(
                            "release.assets.{platform}.dest must be a safe relative path: '{}'",
                            asset.dest
                        ),
                    });
                }
                Some(ResolvedReleaseAsset {
                    url: asset.url.trim().to_string(),
                    sha256,
                    dest: data_dir.join(dest_path),
                })
            }
            None => None,
        };

        let mut all_manifest_deps: Vec<PluginId> = manifest.requires.plugins;
        for dep_id in manifest.dependencies.keys() {
            if !all_manifest_deps.contains(dep_id) {
                all_manifest_deps.push(dep_id.clone());
            }
        }

        let build_steps = effective_build_steps(spec, manifest.build.cmd.as_ref());
        let build_outputs = effective_build_outputs(
            id,
            AdapterKind::Native,
            spec,
            root,
            data_dir,
            !build_steps.is_empty(),
            &manifest.build.outputs,
        )?;

        Ok(ResolvedPlugin {
            id: id.clone(),
            name: plugin_context_name(id, spec),
            adapter: AdapterKind::Native,
            init,
            recipe_hash,
            lua_paths,
            entry,
            module_prefixes,
            opts: spec.opts.clone(),
            config_file: resolve_config_file(spec, config_dir),
            checkout_dir: root.to_path_buf(),
            plugin_dir: root.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            commit: None,
            event_script,
            rex_api: manifest.rex_api,
            blocks,
            service,
            release_asset,
            release_asset_hashes,
            transitive_deps: manifest.dependencies,
            build_steps,
            build_outputs,
            required_bins: manifest.requires.bins,
            deps: merge_deps(&spec.deps, &all_manifest_deps),
            optional: manifest.optional.plugins,
            version: manifest.version,
            ready: true,
        })
    }
}
