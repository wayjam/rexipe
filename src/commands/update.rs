use super::paths::{
    check_plugin_rex_api, load_lockfile, load_user_config, resolve_effective_plugin_root,
    resolve_plugin_root, skipped_plugin_ids, RuntimePaths,
};
use super::sync::{run_git_tasks_with_sink, short_rev, with_stage};
use super::transaction::{
    collect_active_specs, commit_generation_and_reload, merge_transitive_deps, Discovery,
    GenerationBackup,
};
use crate::adapter::AdapterRegistry;
use crate::build_state::evaluate_build_readiness;
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::{
    cleanup_stale_clone_staging_dirs, compute_build_steps_hash, compute_git_tree_hash,
    CheckoutStatus, GitRunner,
};
use crate::model::config::{TargetOs, UserPluginSpec};
use crate::model::history::HistoryOperation;
use crate::model::lockfile::LockedPlugin;
use crate::model::source::PluginId;
use crate::progress::{NoopSink, ProgressSink};
use crate::release::ensure_release_asset;
use crate::rex_api::detect_rex_api_revision;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateEntry {
    pub id: String,
    pub old_rev: String,
    pub new_rev: String,
    pub resolved_version: String,
    pub changed: bool,
    pub commits: Vec<String>,
    pub needs_build: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateReport {
    #[serde(default)]
    pub pending_builds: Vec<String>,
    pub updated: Vec<UpdateEntry>,
    pub skipped_pinned: Vec<String>,
    pub reloaded: bool,
}

pub fn cmd_update(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    no_reload: bool,
) -> Result<UpdateReport, RexipeError> {
    let mut sink = NoopSink;
    cmd_update_with_sink(paths, target_id, no_reload, &mut sink)
}

pub fn cmd_update_with_sink(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    no_reload: bool,
    sink: &mut dyn ProgressSink,
) -> Result<UpdateReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    GenerationBackup::run(|backup| {
        update(paths, UpdateSelection::Latest(target_id), no_reload, backup, sink)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExactTarget {
    pub rev: String,
    pub resolved_version: String,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum UpdateSelection<'a> {
    Latest(Option<&'a str>),
    Exact(&'a BTreeMap<PluginId, ExactTarget>),
}

pub(super) fn update(
    paths: &RuntimePaths,
    selection: UpdateSelection<'_>,
    no_reload: bool,
    backup: &mut GenerationBackup,
    sink: &mut dyn ProgressSink,
) -> Result<UpdateReport, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let mut lockfile = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let current_os = TargetOs::current();
    let (filter_id, exact) = match selection {
        UpdateSelection::Latest(Some(raw)) => {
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
            (Some(id), None)
        }
        UpdateSelection::Latest(None) => (None, None),
        UpdateSelection::Exact(targets) => {
            if targets.is_empty() {
                return Err(RexipeError::Config("No eligible updates".into()));
            }
            let active = collect_active_specs(paths, &cfg, current_os, Discovery::RequireComplete)?;
            for id in targets.keys() {
                let Some((spec, _)) = active.get(id) else {
                    return Err(RexipeError::Drift(format!("plugin '{id}' no longer active")));
                };
                if !spec.enabled || !spec.applies_to_os(current_os) || spec.pin
                    || spec.source.is_local() || resolve_effective_plugin_root(paths, &cfg, id, spec)?.1
                {
                    return Err(RexipeError::Drift(format!("plugin '{id}' no longer eligible")));
                }
                let repo = paths.store_dir().join(id.as_str());
                if GitRunner::is_dirty(&repo)? {
                    return Err(crate::git::GitError::DirtyWorkingTree { path: repo }.into());
                }
            }
            for (id, (spec, _)) in &active {
                if !spec.enabled || !spec.applies_to_os(current_os) || targets.contains_key(id)
                    || spec.source.is_local() || resolve_effective_plugin_root(paths, &cfg, id, spec)?.1
                {
                    continue;
                }
                let head = GitRunner::rev_parse_head(&paths.store_dir().join(id.as_str()))?;
                if !lockfile.find(id).is_some_and(|e| e.rev == head && e.source == spec.source) {
                    return Err(RexipeError::Drift(format!(
                        "unreviewed plugin '{id}' differs from its lock entry; run sync first"
                    )));
                }
            }
            (None, Some((targets, active)))
        }
    };
    let registry = AdapterRegistry::default();
    let current_api = detect_rex_api_revision();
    let config_dir = paths.config_dir();

    fs::create_dir_all(paths.store_dir()).map_err(|source| RexipeError::Io {
        path: paths.store_dir(),
        source,
    })?;
    cleanup_stale_clone_staging_dirs(&paths.store_dir(), None);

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

        let mut fetch_tasks: Vec<(PluginId, String, PathBuf, bool)> = Vec::new();
        for (id, spec) in &wave {
            if let Some((_, active)) = &exact {
                if !active.get(id).is_some_and(|(old, _)| {
                    old.source == spec.source && old.target() == spec.target()
                }) {
                    return Err(RexipeError::Drift(format!(
                        "dependency '{id}' is new or changed and requires a separate review"
                    )));
                }
                continue;
            }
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
            if GitRunner::checkout_missing(&repo_dir) {
                let url = spec.source.clone_url().ok_or_else(|| {
                    RexipeError::Runtime(format!("missing clone url for plugin '{id}'"))
                })?;
                fetch_tasks.push((id.clone(), url, repo_dir, false));
            } else if is_target && !spec.pin {
                GitRunner::validate_checkout(&repo_dir)?;
                fetch_tasks.push((id.clone(), String::new(), repo_dir, true));
            } else if let Some(entry) = lockfile.find(id) {
                let head = GitRunner::validate_checkout(&repo_dir)?;
                if head != entry.rev {
                    fetch_tasks.push((id.clone(), String::new(), repo_dir, true));
                }
            } else {
                GitRunner::validate_checkout(&repo_dir)?;
            }
        }
        run_git_tasks_with_sink(fetch_tasks, sink)?;

        let mut next_discovered: Vec<(PluginId, UserPluginSpec)> = Vec::new();
        for (id, spec) in wave {
            let plugin_data_dir = paths.plugin_data_dir(&id);
            fs::create_dir_all(&plugin_data_dir).map_err(|source| RexipeError::Io {
                path: plugin_data_dir.clone(),
                source,
            })?;

            let approved = exact.as_ref().and_then(|(targets, _)| targets.get(&id));
            let is_target = if exact.is_some() {
                approved.is_some()
            } else {
                filter_id.as_ref().is_none_or(|t| t == &id)
            };
            let (effective_root, is_dev) = resolve_effective_plugin_root(paths, &cfg, &id, &spec)?;
            let is_local = is_dev || spec.source.is_local();

            let (resolved, resolved_ver_label) = if is_local {
                let resolved = with_stage(sink, id.as_str(), "verify", || {
                    let resolved = registry.resolve(
                        &id,
                        &spec,
                        &effective_root,
                        &plugin_data_dir,
                        &config_dir,
                    )?;
                    check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                    let detail = if is_dev {
                        "dev override".to_string()
                    } else {
                        "local source".to_string()
                    };
                    Ok((resolved, detail))
                })?;
                if let Some(asset) = &resolved.release_asset {
                    with_stage(sink, id.as_str(), "release", || {
                        let downloaded = ensure_release_asset(&id, asset)?;
                        Ok((
                            (),
                            if downloaded {
                                format!("downloaded {}", asset.dest.display())
                            } else {
                                format!("verified {}", asset.dest.display())
                            },
                        ))
                    })?;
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
                        if exact.is_none() {
                            with_stage(sink, id.as_str(), "checkout", || {
                                backup.checkout(&repo_dir, &entry.rev)?;
                                Ok(((), format!("rev {}", short_rev(&entry.rev))))
                            })?;
                        }
                        entry.resolved_version.clone()
                    } else {
                        let (_, label) = with_stage(sink, id.as_str(), "checkout", || {
                            let (target_ref, label) =
                                GitRunner::resolve_target(&repo_dir, &spec.target())?;
                            backup.checkout(&repo_dir, &target_ref)?;
                            Ok((
                                (target_ref.clone(), label.clone()),
                                format!("{label} ({})", short_rev(&target_ref)),
                            ))
                        })?;
                        label
                    };

                    let root = resolve_plugin_root(paths, &id, &spec);
                    let resolved = with_stage(sink, id.as_str(), "verify", || {
                        let mut resolved =
                            registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
                        check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                        let build_hash = compute_build_steps_hash(resolved.build_steps());
                        let detail;
                        resolved.checkout_dir = repo_dir.clone();
                        if let Some(entry) = &locked_entry {
                            entry.check_loading(&resolved)?;
                            resolved.commit = Some(entry.rev.clone());
                            let readiness = evaluate_build_readiness(
                                &resolved,
                                Some(entry),
                                Some(&entry.rev),
                                false,
                            )?;
                            resolved.ready = readiness.is_ready();
                            detail = format!(
                                "rev {} tree {}",
                                short_rev(&entry.rev),
                                short_rev(&entry.tree_hash)
                            );
                        } else {
                            let rev = GitRunner::rev_parse_head(&repo_dir)?;
                            let tree_hash = compute_git_tree_hash(&repo_dir, spec.source.subdir())?;
                            resolved.commit = Some(rev.clone());
                            let new_entry = LockedPlugin {
                                id: id.clone(),
                                source: spec.source.clone(),
                                subdir: spec.source.subdir().unwrap_or("").to_string(),
                                adapter: resolved.adapter,
recipe_hash: resolved.recipe_hash.clone(),
                                resolved_version: label.clone(),
                                rev: rev.clone(),
                                tree_hash: tree_hash.clone(),
                                build_cmd_hash: build_hash.clone(),
                                built_rev: if build_hash.is_empty() {
                                    rev.clone()
                                } else {
                                    String::new()
                                },
                                release_assets: resolved.release_asset_hashes.clone(),
                                target: Some(spec.target()),
                            };
                            let readiness = evaluate_build_readiness(
                                &resolved,
                                Some(&new_entry),
                                Some(&rev),
                                false,
                            )?;
                            resolved.ready = readiness.is_ready();
                            lockfile.upsert(new_entry);
                            detail =
                                format!("rev {} tree {}", short_rev(&rev), short_rev(&tree_hash));
                        }
                        Ok((resolved, detail))
                    })?;
                    if let Some(asset) = &resolved.release_asset {
                        with_stage(sink, id.as_str(), "release", || {
                            let downloaded = ensure_release_asset(&id, asset)?;
                            Ok((
                                (),
                                if downloaded {
                                    format!("downloaded {}", asset.dest.display())
                                } else {
                                    format!("verified {}", asset.dest.display())
                                },
                            ))
                        })?;
                    }
                    (resolved, label)
                } else {
                    let old_entry = lockfile.find(&id).cloned();
                    let old_rev = old_entry
                        .as_ref()
                        .map(|e| e.rev.clone())
                        .unwrap_or_default();

                    let resolved_version = with_stage(sink, id.as_str(), "checkout", || {
                        let (target_ref, resolved_version) = match approved {
                            Some(target) => (target.rev.clone(), target.resolved_version.clone()),
                            None => {
                                let (reference, version) =
                                    GitRunner::resolve_target(&repo_dir, &spec.target())?;
                                (GitRunner::rev_parse(&repo_dir, &reference)?, version)
                            }
                        };
                        backup.checkout(&repo_dir, &target_ref)?;
                        Ok((
                            resolved_version.clone(),
                            format!("{resolved_version} ({})", short_rev(&target_ref)),
                        ))
                    })?;

                    let root = resolve_plugin_root(paths, &id, &spec);
                    let (resolved, update_entry) = with_stage(sink, id.as_str(), "verify", || {
                        let new_rev = GitRunner::rev_parse_head(&repo_dir)?;
                        if approved.is_some_and(|target| target.rev != new_rev) {
                            return Err(RexipeError::Drift(format!(
                                "plugin '{id}' did not reach the approved commit"
                            )));
                        }
                        let mut resolved =
                            registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
                        resolved.checkout_dir = repo_dir.clone();
                        resolved.commit = Some(new_rev.clone());
                        check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                        let build_hash = compute_build_steps_hash(resolved.build_steps());
                        let tree_hash = compute_git_tree_hash(&repo_dir, spec.source.subdir())?;

                        let built_rev = if build_hash.is_empty() {
                            new_rev.clone()
                        } else {
                            String::new()
                        };

                        let new_entry = LockedPlugin {
                            id: id.clone(),
                            source: spec.source.clone(),
                            subdir: spec.source.subdir().unwrap_or("").to_string(),
                            adapter: resolved.adapter,
recipe_hash: resolved.recipe_hash.clone(),
                            resolved_version: resolved_version.clone(),
                            rev: new_rev.clone(),
                            tree_hash: tree_hash.clone(),
                            build_cmd_hash: build_hash.clone(),
                            built_rev,
                            release_assets: resolved.release_asset_hashes.clone(),
                            target: Some(spec.target()),
                        };

                        let readiness = evaluate_build_readiness(
                            &resolved,
                            Some(&new_entry),
                            Some(&new_rev),
                            false,
                        )?;
                        let needs_build = readiness.needs_build();
                        resolved.ready = !needs_build;
                        let commits = GitRunner::commit_summary(&repo_dir, &old_rev, &new_rev);
                        let changed = old_rev != new_rev;
                        let detail = if changed {
                            format!(
                                "rev {} -> {} tree {}",
                                short_rev(&old_rev),
                                short_rev(&new_rev),
                                short_rev(&tree_hash)
                            )
                        } else {
                            format!("rev {} unchanged", short_rev(&new_rev))
                        };

                        lockfile.upsert(new_entry);
                        let entry = UpdateEntry {
                            id: id.to_string(),
                            old_rev,
                            new_rev,
                            resolved_version: resolved_version.clone(),
                            changed,
                            commits,
                            needs_build,
                        };
                        Ok(((resolved, entry), detail))
                    })?;
                    if let Some(asset) = &resolved.release_asset {
                        with_stage(sink, id.as_str(), "release", || {
                            let downloaded = ensure_release_asset(&id, asset)?;
                            Ok((
                                (),
                                if downloaded {
                                    format!("downloaded {}", asset.dest.display())
                                } else {
                                    format!("verified {}", asset.dest.display())
                                },
                            ))
                        })?;
                    }
                    updated.push(update_entry);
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
            if exact.is_some() {
                let dep_repo = paths.store_dir().join(dep_id.as_str());
                let already_installed = dep_spec.source.is_local()
                    || (dep_repo.is_dir() && lockfile.find(&dep_id).is_some());
                if !already_installed {
                    return Err(RexipeError::Config(format!(
                        "exact update rejected newly discovered dependency '{dep_id}' requiring installation"
                    )));
                }
            }
            effective_specs.insert(dep_id, dep_spec);
        }
    }

    if let Some((targets, _)) = exact {
        if updated.len() != targets.len() {
            return Err(RexipeError::Drift(
                "selected dependencies changed during update; review again".into(),
            ));
        }
    }
    let lock_text = lockfile.to_toml_string().map_err(RexipeError::Runtime)?;
    let pending_builds = super::build::pending_builds(&resolved_plugins);
    let skipped_ids = skipped_plugin_ids(&cfg, current_os);
    let default_detail = match selection {
        UpdateSelection::Latest(None) => Some("update all".into()),
        UpdateSelection::Latest(Some(id)) => Some(format!("update {id}")),
        UpdateSelection::Exact(targets) => Some(format!(
            "update {}",
            targets
                .keys()
                .map(PluginId::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    };
    let reloaded = commit_generation_and_reload(
        backup,
        paths,
        &cfg,
        resolved_plugins,
        &skipped_ids,
        Some(&lock_text),
        no_reload,
        HistoryOperation::Update,
        default_detail,
    )?;

    Ok(UpdateReport {
        pending_builds,
        updated,
        skipped_pinned,
        reloaded,
    })
}

#[derive(Debug, Serialize, Deserialize)]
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
    let mut sink = NoopSink;
    cmd_outdated_with_sink(paths, &mut sink)
}

pub fn cmd_outdated_with_sink(
    paths: &RuntimePaths,
    sink: &mut dyn ProgressSink,
) -> Result<Vec<OutdatedEntry>, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let cfg = load_user_config(&paths.config_path)?;
    let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let current_os = TargetOs::current();
    let active_specs = collect_active_specs(paths, &cfg, current_os, Discovery::BestEffort)?;

    let mut fetch_repos: Vec<(PluginId, String, PathBuf, bool)> = Vec::new();
    for (id, (spec, _)) in &active_specs {
        if !spec.enabled || !spec.applies_to_os(current_os) {
            continue;
        }
        let (_, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        if is_dev || spec.source.is_local() {
            continue;
        }
        let repo_dir = paths.store_dir().join(id.as_str());
        if GitRunner::checkout_status(&repo_dir) == CheckoutStatus::Valid {
            fetch_repos.push((id.clone(), String::new(), repo_dir, true));
        }
    }
    run_git_tasks_with_sink(fetch_repos, sink)?;

    let mut results = Vec::new();
    for (id, (spec, is_transitive)) in &active_specs {
        if !spec.enabled || !spec.applies_to_os(current_os) {
            continue;
        }
        let (_, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        let entry = with_stage(sink, id.as_str(), "check", || {
            if is_dev || spec.source.is_local() {
                let entry = OutdatedEntry {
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
                };
                let detail = if is_dev {
                    "dev override".to_string()
                } else {
                    "local source".to_string()
                };
                return Ok((entry, detail));
            }

            let repo_dir = paths.store_dir().join(id.as_str());
            let locked = lock.find(id);
            let current_version = locked
                .map(|e| e.resolved_version.clone())
                .filter(|v| !v.is_empty());
            let status = GitRunner::checkout_status(&repo_dir);
            let current_rev = locked.map(|e| e.rev.clone()).or_else(|| {
                (status == CheckoutStatus::Valid)
                    .then(|| GitRunner::rev_parse_head(&repo_dir).ok())
                    .flatten()
            });

            if status == CheckoutStatus::Invalid {
                return Err(crate::git::GitError::InvalidCheckout {
                    path: repo_dir,
                    reason: "run rexipe doctor before checking updates".into(),
                }.into());
            }
            if status == CheckoutStatus::Missing {
                let entry = OutdatedEntry {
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
                };
                return Ok((entry, "checkout missing".into()));
            }

            let (target_ref, latest_version) =
                GitRunner::resolve_target(&repo_dir, &spec.target())?;
            let latest_rev = GitRunner::rev_parse(&repo_dir, &target_ref)?;
            let outdated = current_rev.as_deref() != Some(latest_rev.as_str());
            let commits = match current_rev.as_deref() {
                Some(cur) if cur != latest_rev => {
                    GitRunner::commit_summary(&repo_dir, cur, &latest_rev)
                }
                _ => Vec::new(),
            };
            let detail = if outdated {
                format!(
                    "outdated: {} -> {}",
                    current_rev.as_deref().map(short_rev).unwrap_or("unlocked"),
                    short_rev(&latest_rev)
                )
            } else if spec.pin {
                format!("pinned at {}", short_rev(&latest_rev))
            } else {
                format!("up to date at {}", short_rev(&latest_rev))
            };

            let entry = OutdatedEntry {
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
            };
            Ok((entry, detail))
        })?;
        results.push(entry);
    }

    Ok(results)
}
