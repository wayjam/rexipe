use super::paths::{
    load_lockfile, load_user_config, plugin_checkout_installed, resolve_effective_plugin_root,
    RuntimePaths,
};
use crate::adapter::AdapterRegistry;
use crate::build_state::evaluate_build_readiness;
use crate::error::RexipeError;
use crate::model::ir::ResolvedPlugin;
use crate::model::source::PluginId;
use crate::rex_api::find_rex_binary;
use crate::service::{
    current_unit_path, disable_service, effective_service_command, enable_service,
    is_service_active, run_service_foreground,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceStatusItem {
    pub id: String,
    pub kind: String,
    pub unit_path: PathBuf,
    pub installed: bool,
    pub active: bool,
    pub command: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceToggleReport {
    pub id: String,
    pub unit_path: PathBuf,
    pub enabled: bool,
    pub removed_existing: bool,
}

fn resolve_plugin_for_service(
    paths: &RuntimePaths,
    id_raw: &str,
) -> Result<(PluginId, ResolvedPlugin), RexipeError> {
    let id = PluginId::new(id_raw)?;
    let cfg = load_user_config(&paths.config_path)?;
    let spec = cfg
        .plugins
        .get(&id)
        .ok_or_else(|| RexipeError::Config(format!("plugin '{id}' not found in plugins.toml")))?;
    if !spec.enabled {
        return Err(RexipeError::Config(format!("plugin '{id}' is disabled")));
    }
    let (root, is_dev) = resolve_effective_plugin_root(paths, &cfg, &id, spec)?;
    if !plugin_checkout_installed(paths, &id, spec, &root, is_dev) {
        return Err(RexipeError::Drift(format!(
            "plugin '{id}' checkout missing or invalid at {}; run sync first",
            root.display()
        )));
    }
    let plugin_data_dir = paths.plugin_data_dir(&id);
    fs::create_dir_all(&plugin_data_dir).map_err(|source| RexipeError::Io {
        path: plugin_data_dir.clone(),
        source,
    })?;
    let registry = AdapterRegistry::default();
    let resolved = registry.resolve(&id, spec, &root, &plugin_data_dir, &paths.config_dir())?;
    let is_local = is_dev || spec.source.is_local();
    if !is_local {
        let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
        let entry = lock.find(&id).ok_or_else(|| RexipeError::Drift(format!("plugin '{id}' has no lock entry; run 'rexipe sync'")))?;
        entry.check_loading(&resolved)?;
        let readiness = evaluate_build_readiness(&resolved, Some(entry), None, false)?;
        if readiness.needs_build() {
            return Err(RexipeError::Drift(format!(
                "plugin '{id}' requires build before enabling service: run 'rexipe build {id} --yes'"
            )));
        }
    }
    Ok((id, resolved))
}

pub fn cmd_service_enable(
    paths: &RuntimePaths,
    id_raw: &str,
) -> Result<ServiceToggleReport, RexipeError> {
    let (id, resolved) = resolve_plugin_for_service(paths, id_raw)?;
    let svc = resolved.service.ok_or_else(|| {
        RexipeError::Config(format!(
            "plugin '{id}' does not declare [service] or [events] in rexipe.toml or its recipe"
        ))
    })?;
    let rex_bin = find_rex_binary();
    let unit_path = enable_service(&id, &svc, &resolved.data_dir, rex_bin.as_deref())?;
    Ok(ServiceToggleReport {
        id: id.to_string(),
        unit_path,
        enabled: true,
        removed_existing: false,
    })
}

pub fn cmd_service_disable(id_raw: &str) -> Result<ServiceToggleReport, RexipeError> {
    let id = PluginId::new(id_raw)?;
    let (unit_path, existed) = disable_service(&id)?;
    Ok(ServiceToggleReport {
        id: id.to_string(),
        unit_path,
        enabled: false,
        removed_existing: existed,
    })
}

pub fn cmd_service_status(
    paths: &RuntimePaths,
    id_filter: Option<&str>,
) -> Result<Vec<ServiceStatusItem>, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let filter_id = id_filter.map(PluginId::new).transpose()?;
    let registry = AdapterRegistry::default();
    let config_dir = paths.config_dir();
    let rex_bin = find_rex_binary();
    let mut items = Vec::new();

    for (id, spec) in &cfg.plugins {
        if filter_id.as_ref().is_some_and(|f| f != id) {
            continue;
        }
        let Ok((root, is_dev)) = resolve_effective_plugin_root(paths, &cfg, id, spec) else {
            continue;
        };
        if !plugin_checkout_installed(paths, id, spec, &root, is_dev) {
            continue;
        }
        let Ok(resolved) =
            registry.resolve(id, spec, &root, &paths.plugin_data_dir(id), &config_dir)
        else {
            continue;
        };
        let Some(svc) = resolved.service else {
            continue;
        };
        let unit_path = current_unit_path(id)?;
        let installed = unit_path.is_file();
        let active = is_service_active(id).unwrap_or(false);
        let kind = match svc.kind {
            crate::model::plugin_manifest::ServiceKind::RexScript => "rex-script",
            crate::model::plugin_manifest::ServiceKind::Process => "process",
        }
        .to_string();
        let command = effective_service_command(&svc, rex_bin.as_deref());
        items.push(ServiceStatusItem {
            id: id.to_string(),
            kind,
            unit_path,
            installed,
            active,
            command,
        });
    }

    Ok(items)
}

pub fn cmd_service_run(paths: &RuntimePaths, id_raw: &str) -> Result<i32, RexipeError> {
    let (id, resolved) = resolve_plugin_for_service(paths, id_raw)?;
    let svc = resolved.service.ok_or_else(|| {
        RexipeError::Config(format!(
            "plugin '{id}' does not declare [service] or [events] in rexipe.toml or its recipe"
        ))
    })?;
    let rex_bin = find_rex_binary();
    run_service_foreground(&id, &svc, &resolved.data_dir, rex_bin.as_deref())
}
