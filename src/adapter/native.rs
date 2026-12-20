use crate::adapter::{
    effective_build_cmd, merge_deps, module_prefix_from_entry, resolve_config_file, AdapterError,
    PluginAdapter,
};
use crate::model::config::UserPluginSpec;
use crate::model::ir::{AdapterKind, ResolvedBlockPlugin, ResolvedPlugin, ResolvedService};
use crate::model::plugin_manifest::{NativePluginManifest, ServiceKind};
use crate::model::source::PluginId;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub struct NativeAdapter;

const MANIFEST_FILE: &str = "rex-plugin.toml";

fn resolve_plugin_path(
    root: &Path,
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
    let path = Path::new(trimmed);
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
        Ok(root.join(path))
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

        let event_script = manifest
            .events
            .entry
            .as_deref()
            .map(|e| resolve_plugin_path(root, e, "events.entry", id))
            .transpose()?;

        let block_plugin = match manifest.block_plugin {
            Some(bp) => {
                if bp.command.is_empty() {
                    return Err(AdapterError::ResolutionFailed {
                        id: id.clone(),
                        adapter: AdapterKind::Native,
                        root: root.to_path_buf(),
                        reason: "block_plugin.command cannot be empty".to_string(),
                    });
                }
                let mut command = Vec::with_capacity(bp.command.len());
                let exe = resolve_plugin_path(root, &bp.command[0], "block_plugin.command[0]", id)?;
                command.push(exe.to_string_lossy().into_owned());
                command.extend(bp.command.into_iter().skip(1));
                let name = bp
                    .name
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| id.as_str().to_string());
                Some(ResolvedBlockPlugin {
                    name,
                    command,
                    env: bp.env,
                    enabled: bp.enabled,
                })
            }
            None => None,
        };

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
                        let abs_entry = resolve_plugin_path(root, entry_raw, "service.entry", id)?;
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
                            resolve_plugin_path(root, first, "service.command[0]", id)?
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
            rex_api: manifest.rex_api,
            block_plugin,
            service,
            build_cmd,
            required_bins: manifest.requires.bins,
            deps: merge_deps(&spec.deps, &manifest.requires.plugins),
            ready: true,
        })
    }
}
