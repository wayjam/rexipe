use super::daemon::{daemon_status, DaemonStatus};
use super::paths::{
    bin_in_path, check_plugin_rex_api, is_config_readonly, load_lockfile, load_user_config,
    plugin_checkout_installed, resolve_effective_plugin_root, skipped_plugin_ids, RuntimePaths,
};
use super::transaction::{collect_active_specs, Discovery};
use crate::adapter::AdapterRegistry;
use crate::build_state::{evaluate_build_readiness, format_build_cmd_display, BuildStatus};
use crate::deps::sort_resolved_plugins;
use crate::error::{CleanupFailure, PostCommitFailure, RexipeError};
use crate::fs_util::{write_file_atomic, ProcessLock};
use crate::git::{is_rexipe_clone_staging_dir, CheckoutStatus, GitRunner};
use crate::model::config::TargetOs;
use crate::model::source::PluginId;
use crate::release::sha256_file;
use crate::rex_api::detect_rex_api_revision;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
pub struct PluginListItem {
    pub id: String,
    pub source: String,
    pub enabled: bool,
    pub pin: bool,
    pub dev: bool,
    pub transitive: bool,
    pub editable: bool,
    pub version: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    pub locked_version: Option<String>,
    pub locked_rev: Option<String>,
    pub adapter: Option<String>,
    pub installed: bool,
    pub needs_build: bool,
    #[serde(default)]
    pub build_status: BuildStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_build_outputs: Vec<String>,
    pub build_cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_steps: Vec<String>,
    pub blocks: Vec<String>,
    pub has_service: bool,
    pub daemon: Option<DaemonStatus>,
    pub plugin_dir: PathBuf,
    pub deps: Vec<String>,
}

impl PluginListItem {
    pub fn has_build(&self) -> bool {
        !self.build_steps.is_empty()
            || self
                .build_cmd
                .as_deref()
                .is_some_and(|cmd| !cmd.trim().is_empty())
    }

    pub fn effective_build_steps(&self) -> Vec<&str> {
        if !self.build_steps.is_empty() {
            return self.build_steps.iter().map(String::as_str).collect();
        }
        self.build_cmd
            .as_deref()
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty())
            .into_iter()
            .collect()
    }
}

pub fn cmd_list(paths: &RuntimePaths) -> Result<Vec<PluginListItem>, RexipeError> {
    let mut readonly = BTreeSet::new();
    let cfg = super::paths::load_config_with_origins(&paths.config_path, |path, plugins| {
        if is_config_readonly(path) {
            readonly.extend(plugins.keys().cloned());
        }
    })?;
    let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let registry = AdapterRegistry::default();
    let config_dir = paths.config_dir();
    let active_specs =
        collect_active_specs(paths, &cfg, TargetOs::current(), Discovery::BestEffort)?;

    let mut items = Vec::new();
    for (id, (spec, is_transitive)) in &active_specs {
        let (root, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        let installed = plugin_checkout_installed(paths, id, spec, &root, is_dev);
        let locked = lock.find(id);
        let locked_rev = locked.map(|e| e.rev.clone());
        let locked_version = locked
            .map(|e| e.resolved_version.clone())
            .filter(|v| !v.is_empty());
        let mut adapter = locked.map(|e| e.adapter.as_str().to_string());
        let mut needs_build = false;
        let mut build_status = BuildStatus::NotRequired;
        let mut missing_build_outputs = Vec::new();
        let mut build_cmd = None;
        let mut build_steps = Vec::new();
        let mut blocks = Vec::new();
        let mut has_service = false;
        let mut deps: Vec<String> = spec.deps.iter().map(ToString::to_string).collect();

        if installed {
            if let Ok(resolved) =
                registry.resolve(id, spec, &root, &paths.plugin_data_dir(id), &config_dir)
            {
                adapter = Some(resolved.adapter.as_str().to_string());
                deps = resolved.deps.iter().map(ToString::to_string).collect();
                blocks = resolved
                    .blocks
                    .iter()
                    .map(|b| b.flavor.clone().unwrap_or_else(|| b.name.clone()))
                    .collect();
                has_service = !*is_transitive && resolved.service.is_some();
                let is_local = is_dev || spec.source.is_local();
                let rev = if !is_local && resolved.has_build() {
                    Some(GitRunner::validate_checkout(
                        &paths.store_dir().join(id.as_str()),
                    )?)
                } else {
                    None
                };
                let readiness =
                    evaluate_build_readiness(&resolved, locked, rev.as_deref(), is_local)?;
                needs_build = readiness.needs_build();
                build_status = readiness.status;
                missing_build_outputs = readiness.missing_outputs;
                if !is_local {
                    build_cmd = format_build_cmd_display(resolved.build_steps());
                    if resolved.build_steps.len() > 1 {
                        build_steps = resolved.build_steps;
                    }
                }
            }
        }

        items.push(PluginListItem {
            id: id.to_string(),
            source: spec.source.canonical_string(),
            enabled: spec.enabled,
            pin: spec.pin,
            dev: is_dev,
            transitive: *is_transitive,
            editable: !is_transitive && !readonly.contains(id),
            version: spec.version.as_ref().map(ToString::to_string),
            branch: spec.branch.clone(),
            locked_version,
            locked_rev,
            adapter,
            installed,
            needs_build,
            build_status,
            missing_build_outputs,
            build_cmd,
            build_steps,
            blocks,
            has_service,
            daemon: daemon_status(id, &spec.source, has_service),
            plugin_dir: root,
            deps,
        });
    }
    Ok(items)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DoctorReport {
    pub config_exists: bool,
    pub lockfile_exists: bool,
    pub git_available: bool,
    pub rex_available: bool,
    pub rex_api_revision: Option<u32>,
    pub missing_bins: Vec<String>,
    pub issues: Vec<String>,
    #[serde(default)]
    pub install_source: Option<String>,
    #[serde(default)]
    pub exe_path: Option<PathBuf>,
}

fn parse_manifest_rexipe_bin(manifest_path: &std::path::Path) -> Option<PathBuf> {
    let content = fs::read_to_string(manifest_path).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("rexipe_bin = ") {
            let unquoted = rest.trim_matches(|c| c == ',' || c == '"' || c == '\'');
            if !unquoted.is_empty() {
                return Some(PathBuf::from(unquoted));
            }
        }
    }
    None
}

fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

pub fn detect_install_source(exe: &std::path::Path) -> String {
    let s = exe.to_string_lossy();
    if s.contains("/nix/store/") || s.contains("/nix/var/nix/profiles/") {
        "nix".to_string()
    } else if s.contains("/.cargo/bin/") {
        "cargo".to_string()
    } else if s.contains("/.local/bin/") {
        "user_local_bin".to_string()
    } else if s.contains("/Cellar/rexipe/") {
        "homebrew".to_string()
    } else if s.contains("/target/debug/") || s.contains("/target/release/") {
        "source_checkout".to_string()
    } else {
        "custom".to_string()
    }
}

pub fn cmd_doctor(paths: &RuntimePaths) -> Result<DoctorReport, RexipeError> {
    let mut issues = Vec::new();
    let config_exists = paths.config_path.is_file();
    let lockfile_exists = paths.lockfile_path.is_file();
    let git_available = bin_in_path("git");
    let rex_available = bin_in_path("rex");
    let rex_api_revision = if rex_available {
        detect_rex_api_revision()
    } else {
        None
    };
    let current_exe = std::env::current_exe().ok();
    let install_source = current_exe.as_deref().map(detect_install_source);

    if let Some(manifest_bin) = parse_manifest_rexipe_bin(&paths.manifest_path()) {
        if !manifest_bin.is_file() {
            issues.push(format!(
                "manager worker binary missing at {}; run 'rexipe sync'",
                manifest_bin.display()
            ));
        } else if let Some(cur) = &current_exe {
            if !same_file(&manifest_bin, cur) {
                issues.push(format!(
                    "manager worker binary mismatch: manifest has {}, current CLI is {}; run 'rexipe sync'",
                    manifest_bin.display(),
                    cur.display()
                ));
            }
        }
    }

    if !config_exists {
        issues.push(format!("missing config: {}", paths.config_path.display()));
    }
    if !git_available {
        issues.push("git executable not found in PATH".to_string());
    }
    if !rex_available {
        issues.push("rex executable not found in PATH".to_string());
    }

    let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let mut missing_bins = BTreeSet::new();
    if config_exists {
        match load_user_config(&paths.config_path) {
            Ok(cfg) => {
                let registry = AdapterRegistry::default();
                let config_dir = paths.config_dir();
                let current_os = TargetOs::current();
                let active_specs =
                    collect_active_specs(paths, &cfg, current_os, Discovery::BestEffort)?;
                let mut resolved_all = Vec::new();
                for (id, (spec, _is_transitive)) in &active_specs {
                    if !spec.enabled || !spec.applies_to_os(current_os) {
                        continue;
                    }
                    let (root, is_dev) = match resolve_effective_plugin_root(paths, &cfg, id, spec)
                    {
                        Ok(pair) => pair,
                        Err(err) => {
                            issues.push(err.to_string());
                            continue;
                        }
                    };
                    if !is_dev && !spec.source.is_local() {
                        let repo_dir = paths.store_dir().join(id.as_str());
                        match GitRunner::checkout_status(&repo_dir) {
                            CheckoutStatus::Missing => {
                                issues.push(format!(
                                    "plugin '{id}' not installed at {}",
                                    root.display()
                                ));
                                continue;
                            }
                            CheckoutStatus::Invalid => {
                                issues.push(format!(
                                    "plugin '{id}' checkout at {} is not a valid git checkout",
                                    repo_dir.display()
                                ));
                                continue;
                            }
                            CheckoutStatus::Valid => {
                                if lock.find(id).is_none() {
                                    issues.push(format!(
                                        "plugin '{id}' has no lock entry; run 'rexipe sync'"
                                    ));
                                }
                            }
                        }
                    }
                    if !root.is_dir() {
                        issues.push(format!("plugin '{id}' not installed at {}", root.display()));
                        continue;
                    }
                    match registry.resolve(id, spec, &root, &paths.plugin_data_dir(id), &config_dir)
                    {
                        Err(err) => issues.push(err.to_string()),
                        Ok(resolved) => {
                            for bin in &resolved.required_bins {
                                if !bin_in_path(bin) {
                                    missing_bins.insert(bin.clone());
                                }
                            }

                            if let Err(err) = check_plugin_rex_api(
                                id,
                                resolved.rex_api.as_deref(),
                                rex_api_revision,
                            ) {
                                issues.push(err.to_string());
                            }

                            let is_local = is_dev || spec.source.is_local();
                            let readiness =
                                evaluate_build_readiness(&resolved, lock.find(id), None, is_local)?;
                            if readiness.needs_build() {
                                if !readiness.missing_outputs.is_empty() {
                                    issues.push(format!(
                                        "plugin '{id}' requires build (missing outputs: {}): run 'rexipe build {id} --yes'",
                                        readiness.missing_outputs.join(", ")
                                    ));
                                } else {
                                    issues.push(format!(
                                        "plugin '{id}' requires build: run 'rexipe build {id} --yes'"
                                    ));
                                }
                            }

                            if let Some(asset) = &resolved.release_asset {
                                if !asset.dest.is_file() {
                                    issues.push(format!(
                                        "plugin '{id}' release asset missing at {}; run 'rexipe sync'",
                                        asset.dest.display()
                                    ));
                                } else {
                                    match sha256_file(&asset.dest) {
                                        Ok(actual) if actual != asset.sha256 => {
                                            issues.push(format!(
                                                "plugin '{id}' release asset sha256 mismatch at {}; run 'rexipe sync'",
                                                asset.dest.display()
                                            ));
                                        }
                                        Err(err) => {
                                            issues.push(format!(
                                                "plugin '{id}' release asset unreadable at {}: {err}",
                                                asset.dest.display()
                                            ));
                                        }
                                        Ok(_) => {}
                                    }
                                }
                            }
                            if !is_dev && !spec.source.is_local() {
                                if let Some(entry) = lock.find(id) {
                                    if let Err(err) = entry.check_loading(&resolved) {
                                        issues.push(format!("{err}; run 'rexipe sync'"));
                                    }
                                    if !resolved.release_asset_hashes.is_empty()
                                        && entry.release_assets != resolved.release_asset_hashes
                                    {
                                        issues.push(format!(
                                        "plugin '{id}' release_assets lockfile drift; run 'rexipe sync'"
                                    ));
                                    }
                                }
                            }

                            let package_json_path = root.join("package.json");
                            if package_json_path.is_file() {
                                if !bin_in_path("node") {
                                    missing_bins.insert("node".to_string());
                                }
                                if let Ok(raw) = fs::read_to_string(&package_json_path) {
                                    if let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw)
                                    {
                                        let has_deps = pkg
                                            .get("dependencies")
                                            .and_then(|d| d.as_object())
                                            .is_some_and(|m| !m.is_empty());
                                        if has_deps
                                            && !root.join("node_modules").is_dir()
                                            && !resolved.has_build()
                                        {
                                            issues.push(format!(
                                            "plugin '{id}' has package.json dependencies without node_modules; set build = \"npm ci\" in plugins.toml and run 'rexipe build {id} --yes'"
                                        ));
                                        }
                                    }
                                }
                            }

                            resolved_all.push(resolved);
                        }
                    }
                }
                let skipped_ids = skipped_plugin_ids(&cfg, current_os);
                if let Err(err) = sort_resolved_plugins(resolved_all, &skipped_ids) {
                    issues.push(err.to_string());
                }
            }
            Err(e) => issues.push(e.to_string()),
        }
    }

    Ok(DoctorReport {
        config_exists,
        lockfile_exists,
        git_available,
        rex_available,
        rex_api_revision,
        missing_bins: missing_bins.into_iter().collect(),
        issues,
        install_source,
        exe_path: current_exe,
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CleanReport {
    pub removed_dirs: Vec<PathBuf>,
    pub pruned_lock_entries: Vec<String>,
    pub dry_run: bool,
}

pub fn cmd_clean(
    paths: &RuntimePaths,
    prune_lock: bool,
    dry_run: bool,
    expected_dirs: &[PathBuf],
) -> Result<CleanReport, RexipeError> {
    let _lock = if dry_run {
        None
    } else {
        Some(ProcessLock::acquire(&paths.data_dir)?)
    };
    let cfg = load_user_config(&paths.config_path)?;
    let active_specs =
        collect_active_specs(paths, &cfg, TargetOs::current(), Discovery::RequireComplete)?;
    let declared: BTreeSet<&str> = active_specs.keys().map(PluginId::as_str).collect();
    let lock = if prune_lock {
        load_lockfile(&paths.lockfile_path)?
    } else {
        None
    };

    let mut removed_dirs = Vec::new();
    let store = paths.store_dir();
    if store.is_dir() {
        for entry in fs::read_dir(&store).map_err(|source| RexipeError::Io {
            path: store.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| RexipeError::Io {
                path: store.clone(),
                source,
            })?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !declared.contains(name.as_str()) && !is_rexipe_clone_staging_dir(&path) {
                removed_dirs.push(path);
            }
        }
    }

    removed_dirs.sort_unstable();
    if !expected_dirs.is_empty() && removed_dirs != expected_dirs {
        return Err(RexipeError::Drift(
            "unused checkouts changed; review clean --dry-run again".into(),
        ));
    }
    let mut pruned_lock_entries = Vec::new();
    if let Some(mut lock) = lock {
        lock.plugin.retain(|p| {
            let keep = active_specs.contains_key(&p.id);
            if !keep {
                pruned_lock_entries.push(p.id.to_string());
            }
            keep
        });
        if !pruned_lock_entries.is_empty() && !dry_run {
            if is_config_readonly(&paths.lockfile_path) {
                return Err(RexipeError::Config(format!(
                    "{} is read-only or a symlink",
                    paths.lockfile_path.display()
                )));
            }
            let text = lock.to_toml_string().map_err(RexipeError::Runtime)?;
            write_file_atomic(&paths.lockfile_path, &text)?;
        }
    }

    if !dry_run {
        let mut failures = Vec::new();
        for path in &removed_dirs {
            if let Err(err) = fs::remove_dir_all(path) {
                failures.push(CleanupFailure {
                    id: path.file_name().unwrap().to_string_lossy().into_owned(),
                    operation: "remove_checkout".into(),
                    message: err.to_string(),
                });
            }
        }
        if !failures.is_empty() {
            return Err(RexipeError::PostCommit(Box::new(PostCommitFailure {
                operation: "clean".into(),
                failures,
            })));
        }
    }
    Ok(CleanReport {
        removed_dirs,
        pruned_lock_entries,
        dry_run,
    })
}
