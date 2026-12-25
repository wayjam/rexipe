use super::paths::{
    check_plugin_rex_api, load_lockfile, load_user_config, resolve_effective_plugin_root,
    resolve_plugin_root, run_git_tasks_parallel, skipped_plugin_ids, RuntimePaths,
    MAX_PARALLEL_GIT_WORKERS,
};
use super::transaction::{
    collect_active_specs, commit_generation_and_reload, merge_transitive_deps, Discovery,
    GenerationBackup,
};
use crate::adapter::AdapterRegistry;
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::{compute_build_cmd_hash, compute_git_tree_hash, GitRunner};
use crate::model::config::{TargetOs, UserPluginSpec};
use crate::model::lockfile::LockedPlugin;
use crate::model::source::PluginId;
use crate::release::ensure_release_asset;
use crate::rex_api::detect_rex_api_revision;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Serialize)]
pub struct UpdateEntry {
    pub id: String,
    pub old_rev: String,
    pub new_rev: String,
    pub resolved_version: String,
    pub changed: bool,
    pub commits: Vec<String>,
    pub needs_build: bool,
}

#[derive(Debug, Serialize)]
pub struct UpdateReport {
    pub updated: Vec<UpdateEntry>,
    pub skipped_pinned: Vec<String>,
    pub reloaded: bool,
}

pub fn cmd_update(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    no_reload: bool,
) -> Result<UpdateReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let mut backup = GenerationBackup::default();
    update(paths, target_id, no_reload, &mut backup).map_err(|err| backup.rollback(err))
}

fn update(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    no_reload: bool,
    backup: &mut GenerationBackup,
) -> Result<UpdateReport, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let filter_id = match target_id {
        Some(raw) => {
            let id = PluginId::new(raw)?;
            if !cfg.plugins.contains_key(&id)
                && !collect_active_specs(paths, &cfg, TargetOs::current(), Discovery::BestEffort)?
                    .contains_key(&id)
            {
                return Err(RexipeError::Config(format!(
                    "plugin '{id}' is not declared in {}",
                    paths.config_path.display()
                )));
            }
            Some(id)
        }
        None => None,
    };

    let mut lockfile = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let registry = AdapterRegistry::default();
    let current_os = TargetOs::current();
    let current_api = detect_rex_api_revision();
    let config_dir = paths.config_dir();

    fs::create_dir_all(paths.store_dir()).map_err(|source| RexipeError::Io {
        path: paths.store_dir(),
        source,
    })?;

    let mut updated = Vec::new();
    let mut skipped_pinned = Vec::new();
    let mut resolved_plugins = Vec::new();
    let mut effective_specs: BTreeMap<PluginId, UserPluginSpec> = cfg.plugins.clone();
    let mut processed: BTreeSet<PluginId> = BTreeSet::new();
    let mut resolved_versions: BTreeMap<PluginId, String> = BTreeMap::new();

    loop {
        let mut wave: Vec<(PluginId, UserPluginSpec)> = Vec::new();
        for (id, spec) in &effective_specs {
            if processed.contains(id) {
                continue;
            }
            if !spec.enabled || !spec.applies_to_os(current_os) {
                processed.insert(id.clone());
                continue;
            }
            wave.push((id.clone(), spec.clone()));
        }
        if wave.is_empty() {
            break;
        }

        let mut fetch_tasks: Vec<(String, PathBuf, bool)> = Vec::new();
        for (id, spec) in &wave {
            let (effective_root, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
            if is_dev || spec.source.is_local() {
                if !effective_root.is_dir() {
                    let kind = if is_dev { "dev override" } else { "local" };
                    return Err(RexipeError::Config(format!(
                        "{kind} plugin '{id}' directory does not exist: {}",
                        effective_root.display()
                    )));
                }
                continue;
            }
            let is_target = filter_id.as_ref().is_none_or(|t| t == id);
            let repo_dir = paths.store_dir().join(id.as_str());
            if !repo_dir.exists() {
                let url = spec.source.clone_url().ok_or_else(|| {
                    RexipeError::Runtime(format!("missing clone url for plugin '{id}'"))
                })?;
                fetch_tasks.push((url, repo_dir, false));
            } else if is_target && !spec.pin {
                fetch_tasks.push((String::new(), repo_dir, true));
            } else if let Some(entry) = lockfile.find(id) {
                let head = GitRunner::rev_parse_head(&repo_dir)?;
                if head != entry.rev {
                    fetch_tasks.push((String::new(), repo_dir, true));
                }
            }
        }
        run_git_tasks_parallel(
            fetch_tasks,
            MAX_PARALLEL_GIT_WORKERS,
            |(url, repo_dir, is_fetch)| {
                if is_fetch {
                    GitRunner::fetch(&repo_dir)?;
                } else {
                    GitRunner::clone(&url, &repo_dir)?;
                }
                Ok(())
            },
        )?;

        let mut next_discovered: Vec<(PluginId, UserPluginSpec)> = Vec::new();
        for (id, spec) in wave {
            let plugin_data_dir = paths.plugin_data_dir(&id);
            fs::create_dir_all(&plugin_data_dir).map_err(|source| RexipeError::Io {
                path: plugin_data_dir.clone(),
                source,
            })?;

            let is_target = filter_id.as_ref().is_none_or(|t| t == &id);
            let (effective_root, is_dev) = resolve_effective_plugin_root(paths, &cfg, &id, &spec)?;
            let is_local = is_dev || spec.source.is_local();

            let (resolved, resolved_ver_label) = if is_local {
                let resolved = registry.resolve(
                    &id,
                    &spec,
                    &effective_root,
                    &plugin_data_dir,
                    &config_dir,
                )?;
                check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                if let Some(asset) = &resolved.release_asset {
                    ensure_release_asset(&id, asset)?;
                }
                (resolved, String::new())
            } else {
                let repo_dir = paths.store_dir().join(id.as_str());
                if !is_target || spec.pin {
                    if is_target && spec.pin {
                        skipped_pinned.push(id.to_string());
                    }
                    let locked_entry = lockfile.find(&id).cloned();
                    let label = if let Some(entry) = &locked_entry {
                        backup.checkout(&repo_dir, &entry.rev)?;
                        entry.resolved_version.clone()
                    } else {
                        let (target_ref, label) =
                            GitRunner::resolve_target(&repo_dir, spec.version.as_ref())?;
                        backup.checkout(&repo_dir, &target_ref)?;
                        label
                    };

                    let root = resolve_plugin_root(paths, &id, &spec);
                    let mut resolved =
                        registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
                    check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                    let build_hash = compute_build_cmd_hash(resolved.build_cmd.as_deref());
                    if let Some(entry) = &locked_entry {
                        resolved.ready = entry.is_ready(&build_hash);
                    } else {
                        let rev = GitRunner::rev_parse_head(&repo_dir)?;
                        let tree_hash = compute_git_tree_hash(&repo_dir, spec.source.subdir())?;
                        let new_entry = LockedPlugin {
                            id: id.clone(),
                            source: spec.source.clone(),
                            subdir: spec.source.subdir().unwrap_or("").to_string(),
                            adapter: resolved.adapter,
                            resolved_version: label.clone(),
                            rev: rev.clone(),
                            tree_hash,
                            build_cmd_hash: build_hash.clone(),
                            built_rev: if build_hash.is_empty() {
                                rev
                            } else {
                                String::new()
                            },
                            release_assets: resolved.release_asset_hashes.clone(),
                        };
                        resolved.ready = new_entry.is_ready(&build_hash);
                        lockfile.upsert(new_entry);
                    }
                    if let Some(asset) = &resolved.release_asset {
                        ensure_release_asset(&id, asset)?;
                    }
                    (resolved, label)
                } else {
                    let old_entry = lockfile.find(&id).cloned();
                    let old_rev = old_entry
                        .as_ref()
                        .map(|e| e.rev.clone())
                        .unwrap_or_default();

                    let (target_ref, resolved_version) =
                        GitRunner::resolve_target(&repo_dir, spec.version.as_ref())?;
                    backup.checkout(&repo_dir, &target_ref)?;

                    let new_rev = GitRunner::rev_parse_head(&repo_dir)?;
                    let root = resolve_plugin_root(paths, &id, &spec);
                    let mut resolved =
                        registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
                    check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                    if let Some(asset) = &resolved.release_asset {
                        ensure_release_asset(&id, asset)?;
                    }
                    let build_hash = compute_build_cmd_hash(resolved.build_cmd.as_deref());
                    let tree_hash = compute_git_tree_hash(&repo_dir, spec.source.subdir())?;

                    let built_rev = if build_hash.is_empty() {
                        new_rev.clone()
                    } else if let Some(prev) = &old_entry {
                        if prev.rev == new_rev
                            && prev.build_cmd_hash == build_hash
                            && prev.built_rev == new_rev
                        {
                            new_rev.clone()
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    };

                    let new_entry = LockedPlugin {
                        id: id.clone(),
                        source: spec.source.clone(),
                        subdir: spec.source.subdir().unwrap_or("").to_string(),
                        adapter: resolved.adapter,
                        resolved_version: resolved_version.clone(),
                        rev: new_rev.clone(),
                        tree_hash,
                        build_cmd_hash: build_hash.clone(),
                        built_rev,
                        release_assets: resolved.release_asset_hashes.clone(),
                    };

                    let needs_build = new_entry.needs_build(&build_hash);
                    resolved.ready = !needs_build;
                    let commits = GitRunner::commit_summary(&repo_dir, &old_rev, &new_rev);
                    let changed = old_rev != new_rev;

                    lockfile.upsert(new_entry);
                    updated.push(UpdateEntry {
                        id: id.to_string(),
                        old_rev,
                        new_rev,
                        resolved_version: resolved_version.clone(),
                        changed,
                        commits,
                        needs_build,
                    });
                    (resolved, resolved_version)
                }
            };

            resolved_versions.insert(id.clone(), resolved_ver_label);
            merge_transitive_deps(
                &id,
                &resolved.transitive_deps,
                &mut effective_specs,
                &mut next_discovered,
                &resolved_versions,
            )?;
            resolved_plugins.push(resolved);
            processed.insert(id);
        }

        for (dep_id, dep_spec) in next_discovered {
            effective_specs.insert(dep_id, dep_spec);
        }
    }

    let lock_text = lockfile.to_toml_string().map_err(RexipeError::Runtime)?;
    let skipped_ids = skipped_plugin_ids(&cfg, current_os);
    let reloaded = commit_generation_and_reload(
        backup,
        paths,
        &cfg,
        resolved_plugins,
        &skipped_ids,
        Some(&lock_text),
        no_reload,
    )?;

    Ok(UpdateReport {
        updated,
        skipped_pinned,
        reloaded,
    })
}

#[derive(Debug, Serialize)]
pub struct OutdatedEntry {
    pub id: String,
    pub source: String,
    pub current_version: Option<String>,
    pub current_rev: Option<String>,
    pub latest_version: Option<String>,
    pub latest_rev: Option<String>,
    pub outdated: bool,
    pub pinned: bool,
    pub dev: bool,
    pub transitive: bool,
    pub commits: Vec<String>,
}

pub fn cmd_outdated(paths: &RuntimePaths) -> Result<Vec<OutdatedEntry>, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let current_os = TargetOs::current();
    let active_specs = collect_active_specs(paths, &cfg, current_os, Discovery::BestEffort)?;

    let mut fetch_repos: Vec<PathBuf> = Vec::new();
    for (id, (spec, _)) in &active_specs {
        if !spec.enabled || !spec.applies_to_os(current_os) {
            continue;
        }
        let (_, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        if is_dev || spec.source.is_local() {
            continue;
        }
        let repo_dir = paths.store_dir().join(id.as_str());
        if repo_dir.is_dir() {
            fetch_repos.push(repo_dir);
        }
    }
    run_git_tasks_parallel(fetch_repos, MAX_PARALLEL_GIT_WORKERS, |repo_dir| {
        GitRunner::fetch(&repo_dir)?;
        Ok(())
    })?;

    let mut results = Vec::new();
    for (id, (spec, is_transitive)) in &active_specs {
        if !spec.enabled || !spec.applies_to_os(current_os) {
            continue;
        }
        let (_, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        if is_dev || spec.source.is_local() {
            results.push(OutdatedEntry {
                id: id.to_string(),
                source: spec.source.canonical_string(),
                current_version: None,
                current_rev: None,
                latest_version: None,
                latest_rev: None,
                outdated: false,
                pinned: spec.pin,
                dev: is_dev,
                transitive: *is_transitive,
                commits: Vec::new(),
            });
            continue;
        }

        let repo_dir = paths.store_dir().join(id.as_str());
        let locked = lock.find(id);
        let current_version = locked
            .map(|e| e.resolved_version.clone())
            .filter(|v| !v.is_empty());
        let current_rev = locked
            .map(|e| e.rev.clone())
            .or_else(|| {
                repo_dir
                    .is_dir()
                    .then(|| GitRunner::rev_parse_head(&repo_dir).ok())
                    .flatten()
            });

        if !repo_dir.is_dir() {
            results.push(OutdatedEntry {
                id: id.to_string(),
                source: spec.source.canonical_string(),
                current_version,
                current_rev,
                latest_version: None,
                latest_rev: None,
                outdated: false,
                pinned: spec.pin,
                dev: false,
                transitive: *is_transitive,
                commits: Vec::new(),
            });
            continue;
        }

        let (target_ref, latest_version) =
            GitRunner::resolve_target(&repo_dir, spec.version.as_ref())?;
        let latest_rev = GitRunner::rev_parse(&repo_dir, &target_ref)?;
        let outdated = current_rev.as_deref() != Some(latest_rev.as_str());
        let commits = match current_rev.as_deref() {
            Some(cur) if cur != latest_rev => {
                GitRunner::commit_summary(&repo_dir, cur, &latest_rev)
            }
            _ => Vec::new(),
        };

        results.push(OutdatedEntry {
            id: id.to_string(),
            source: spec.source.canonical_string(),
            current_version,
            current_rev,
            latest_version: Some(latest_version),
            latest_rev: Some(latest_rev),
            outdated,
            pinned: spec.pin,
            dev: false,
            transitive: *is_transitive,
            commits,
        });
    }

    Ok(results)
}
