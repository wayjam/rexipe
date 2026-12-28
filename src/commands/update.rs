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
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::{compute_build_cmd_hash, compute_git_tree_hash, GitRunner};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactTarget {
    pub rev: String,
    pub resolved_version: String,
}

#[derive(Debug, Clone, Copy)]
pub enum UpdateSelection<'a> {
    All,
    One(&'a str),
    Exact(&'a BTreeMap<PluginId, ExactTarget>),
}

#[derive(Debug, Serialize, Deserialize)]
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
    let selection = match target_id {
        Some(id) => UpdateSelection::One(id),
        None => UpdateSelection::All,
    };
    GenerationBackup::run(|backup| update(paths, selection, no_reload, backup, sink))
}

pub(super) fn update(
    paths: &RuntimePaths,
    selection: UpdateSelection<'_>,
    no_reload: bool,
    backup: &mut GenerationBackup,
    sink: &mut dyn ProgressSink,
) -> Result<UpdateReport, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let exact_targets: Option<&BTreeMap<PluginId, ExactTarget>> = match selection {
        UpdateSelection::Exact(targets) => Some(targets),
        _ => None,
    };
    let filter_id = match selection {
        UpdateSelection::One(raw) => {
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
        UpdateSelection::All | UpdateSelection::Exact(_) => None,
    };
    if let Some(targets) = exact_targets {
        let active = collect_active_specs(paths, &cfg, TargetOs::current(), Discovery::BestEffort)?;
        for id in targets.keys() {
            if !cfg.plugins.contains_key(id) && !active.contains_key(id) {
                return Err(RexipeError::Config(format!(
                    "plugin '{id}' is not declared in {}",
                    paths.config_path.display()
                )));
            }
        }
    }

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

        let mut fetch_tasks: Vec<(PluginId, String, PathBuf, bool)> = Vec::new();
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
            let is_exact_mode = exact_targets.is_some();
            let is_target = match exact_targets {
                Some(targets) => targets.contains_key(id),
                None => filter_id.as_ref().is_none_or(|t| t == id),
            };
            let repo_dir = paths.store_dir().join(id.as_str());
            if !repo_dir.exists() {
                if is_exact_mode {
                    return Err(RexipeError::Drift(format!(
                        "plugin '{id}' checkout missing at {}; refusing to install sibling plugin during exact apply",
                        repo_dir.display()
                    )));
                }
                let url = spec.source.clone_url().ok_or_else(|| {
                    RexipeError::Runtime(format!("missing clone url for plugin '{id}'"))
                })?;
                fetch_tasks.push((id.clone(), url, repo_dir, false));
            } else if is_target && !spec.pin {
                // Exact mode callers already fetched and validated the exact commits under
                // the process lock; reuse those refs so the same commit is applied.
                if !is_exact_mode {
                    fetch_tasks.push((id.clone(), String::new(), repo_dir, true));
                }
            } else if !is_exact_mode {
                if let Some(entry) = lockfile.find(id) {
                    let head = GitRunner::rev_parse_head(&repo_dir)?;
                    if head != entry.rev {
                        fetch_tasks.push((id.clone(), String::new(), repo_dir, true));
                    }
                }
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

            let exact_target = exact_targets.and_then(|targets| targets.get(&id));
            let is_exact_mode = exact_targets.is_some();
            let is_target = match exact_targets {
                Some(targets) => targets.contains_key(&id),
                None => filter_id.as_ref().is_none_or(|t| t == &id),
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
                    let label = if is_exact_mode {
                        // Exact mode skips sibling checkouts so unrelated plugins never move.
                        match &locked_entry {
                            Some(entry) => entry.resolved_version.clone(),
                            None => GitRunner::rev_parse_head(&repo_dir)?,
                        }
                    } else if let Some(entry) = &locked_entry {
                        with_stage(sink, id.as_str(), "checkout", || {
                            backup.checkout(&repo_dir, &entry.rev)?;
                            Ok(((), format!("rev {}", short_rev(&entry.rev))))
                        })?;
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
                        let build_hash = compute_build_cmd_hash(resolved.build_cmd.as_deref());
                        let detail;
                        if let Some(entry) = &locked_entry {
                            resolved.ready = entry.is_ready(&build_hash);
                            detail = format!(
                                "rev {} tree {}",
                                short_rev(&entry.rev),
                                short_rev(&entry.tree_hash)
                            );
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
                            resolved.ready = new_entry.is_ready(&build_hash);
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
                        if let Some(exact) = exact_target {
                            let target_rev = GitRunner::rev_parse(&repo_dir, &exact.rev)?;
                            if target_rev != exact.rev {
                                return Err(RexipeError::Drift(format!(
                                    "expected exact commit '{}' for plugin '{id}', resolved '{}'",
                                    exact.rev, target_rev
                                )));
                            }
                            backup.checkout(&repo_dir, &exact.rev)?;
                            Ok((
                                exact.resolved_version.clone(),
                                format!("{} ({})", exact.resolved_version, short_rev(&exact.rev)),
                            ))
                        } else {
                            let (target_ref, resolved_version) =
                                GitRunner::resolve_target(&repo_dir, &spec.target())?;
                            backup.checkout(&repo_dir, &target_ref)?;
                            Ok((
                                resolved_version.clone(),
                                format!("{resolved_version} ({})", short_rev(&target_ref)),
                            ))
                        }
                    })?;

                    let root = resolve_plugin_root(paths, &id, &spec);
                    let (resolved, update_entry) = with_stage(sink, id.as_str(), "verify", || {
                        let new_rev = GitRunner::rev_parse_head(&repo_dir)?;
                        let mut resolved =
                            registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
                        check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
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
                            tree_hash: tree_hash.clone(),
                            build_cmd_hash: build_hash.clone(),
                            built_rev,
                            release_assets: resolved.release_asset_hashes.clone(),
                            target: Some(spec.target()),
                        };

                        let needs_build = new_entry.needs_build(&build_hash);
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
            if exact_targets.is_some() {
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

    let lock_text = lockfile.to_toml_string().map_err(RexipeError::Runtime)?;
    let skipped_ids = skipped_plugin_ids(&cfg, current_os);
    let default_detail = match selection {
        UpdateSelection::All => Some("update all".into()),
        UpdateSelection::One(id) => Some(format!("update {id}")),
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
        if repo_dir.is_dir() {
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
            let current_rev = locked.map(|e| e.rev.clone()).or_else(|| {
                repo_dir
                    .is_dir()
                    .then(|| GitRunner::rev_parse_head(&repo_dir).ok())
                    .flatten()
            });

            if !repo_dir.is_dir() {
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
                return Ok((entry, "checkout missing".to_string()));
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
