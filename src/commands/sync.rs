use super::paths::{
    check_plugin_rex_api, load_lockfile, load_user_config, resolve_effective_plugin_root,
    run_git_tasks_parallel, skipped_plugin_ids, RuntimePaths, MAX_PARALLEL_GIT_WORKERS,
};
use super::transaction::{
    reconcile_plugin_lock, commit_generation_and_reload, merge_transitive_deps,
    GenerationBackup,
};
use crate::adapter::AdapterRegistry;
use crate::build_state::evaluate_build_readiness;
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::{
    cleanup_stale_clone_staging_dirs, compute_build_steps_hash, compute_git_tree_hash,
    GitRunner,
};
use crate::model::config::{TargetOs, UserPluginSpec};
use crate::model::history::HistoryOperation;
use crate::model::ir::ResolvedPlugin;
use crate::model::lockfile::LockedPlugin;
use crate::model::source::{PluginId, VersionTarget};
use crate::progress::{NoopSink, ProgressEvent, ProgressSink};
use crate::release::ensure_release_asset;
use crate::rex_api::detect_rex_api_revision;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

fn lock_target_matches(
    entry: &LockedPlugin,
    declared: &VersionTarget,
    repo: &Path,
) -> Result<bool, RexipeError> {
    if let Some(target) = &entry.target {
        return Ok(target == declared);
    }
    // Legacy locks have no recorded target. Infer a match from resolved_version so
    // unchanged installs are never advanced blindly, while incompatible edits resolve.
    let resolved = entry.resolved_version.as_str();
    if resolved.is_empty() {
        return Ok(true);
    }
    match declared {
        VersionTarget::Default => {
            let label = GitRunner::default_target_label(repo);
            Ok(resolved == "HEAD" || resolved == label)
        }
        VersionTarget::Version(version) => version
            .matches_resolved_version(resolved)
            .map_err(RexipeError::Config),
        VersionTarget::Branch(branch) => Ok(resolved == branch),
    }
}

fn legacy_target_label(entry: &LockedPlugin) -> String {
    match &entry.target {
        Some(target) => target.to_string(),
        None => format!("legacy({})", entry.resolved_version),
    }
}

pub(super) fn short_rev(rev: &str) -> &str {
    let value = rev.strip_prefix("sha256:").unwrap_or(rev);
    value.get(..8).unwrap_or(value)
}

pub(super) fn with_stage<T>(
    sink: &mut dyn ProgressSink,
    id: &str,
    stage: &str,
    run: impl FnOnce() -> Result<(T, String), RexipeError>,
) -> Result<T, RexipeError> {
    sink.emit(ProgressEvent::StageStart {
        id: id.to_string(),
        stage: stage.to_string(),
    });
    match run() {
        Ok((value, detail)) => {
            sink.emit(ProgressEvent::StageDone {
                id: id.to_string(),
                stage: stage.to_string(),
                detail,
            });
            Ok(value)
        }
        Err(err) => {
            sink.emit(ProgressEvent::StageDone {
                id: id.to_string(),
                stage: stage.to_string(),
                detail: format!("failed: {err}"),
            });
            Err(err)
        }
    }
}

pub(super) fn run_git_tasks_with_sink(
    tasks: Vec<(PluginId, String, PathBuf, bool)>,
    sink: &mut dyn ProgressSink,
) -> Result<(), RexipeError> {
    if tasks.is_empty() {
        return Ok(());
    }
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let workers = scope.spawn(move || {
            run_git_tasks_parallel(tasks, MAX_PARALLEL_GIT_WORKERS, |(id, url, repo, fetch)| {
                let stage = if fetch { "fetch" } else { "clone" };
                let _ = tx.send(ProgressEvent::StageStart {
                    id: id.to_string(),
                    stage: stage.into(),
                });
                let result = if fetch {
                    GitRunner::fetch(&repo)
                } else {
                    GitRunner::clone(&url, &repo)
                };
                let detail = match &result {
                    Ok(()) if fetch => "fetched".into(),
                    Ok(()) => "cloned".into(),
                    Err(err) => format!("failed: {err}"),
                };
                let _ = tx.send(ProgressEvent::StageDone {
                    id: id.to_string(),
                    stage: stage.into(),
                    detail,
                });
                result.map_err(Into::into)
            })
        });
        for event in rx {
            sink.emit(event);
        }
        workers.join().expect("git worker panicked")
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncPlanItem {
    pub id: String,
    pub action: String,
    pub detail: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncReport {
    #[serde(default)]
    pub pending_builds: Vec<String>,
    pub synced: Vec<String>,
    pub skipped: Vec<String>,
    pub manifest_path: PathBuf,
    pub reloaded: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned: Vec<SyncPlanItem>,
}

pub fn cmd_sync(
    paths: &RuntimePaths,
    locked: bool,
    no_reload: bool,
) -> Result<SyncReport, RexipeError> {
    cmd_sync_with_options(paths, locked, no_reload, false)
}

pub fn cmd_sync_with_options(
    paths: &RuntimePaths,
    locked: bool,
    no_reload: bool,
    dry_run: bool,
) -> Result<SyncReport, RexipeError> {
    let mut sink = NoopSink;
    cmd_sync_with_sink(paths, locked, no_reload, dry_run, &mut sink)
}

pub fn cmd_sync_with_sink(
    paths: &RuntimePaths,
    locked: bool,
    no_reload: bool,
    dry_run: bool,
    sink: &mut dyn ProgressSink,
) -> Result<SyncReport, RexipeError> {
    if dry_run {
        return sync_dry_run(paths, locked, sink);
    }
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    GenerationBackup::run(|backup| {
        sync_inner_with_sink(
            paths,
            locked,
            no_reload,
            &[],
            backup,
            sink,
            HistoryOperation::Sync,
            None,
        )
    })
}

fn sync_dry_run(
    paths: &RuntimePaths,
    locked: bool,
    sink: &mut dyn ProgressSink,
) -> Result<SyncReport, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let existing_lock = load_lockfile(&paths.lockfile_path)?;
    if locked && existing_lock.is_none() {
        return Err(RexipeError::Drift(format!(
            "--locked requires an existing lockfile at {}",
            paths.lockfile_path.display()
        )));
    }
    let lockfile = existing_lock.unwrap_or_default();
    let registry = AdapterRegistry::default();
    let current_os = TargetOs::current();
    let current_api = detect_rex_api_revision();
    let config_dir = paths.config_dir();

    let mut effective_specs: BTreeMap<PluginId, UserPluginSpec> = cfg.plugins.clone();
    let mut processed: BTreeSet<PluginId> = BTreeSet::new();
    let mut resolved_versions: BTreeMap<PluginId, String> = BTreeMap::new();
    let mut synced = Vec::new();
    let mut skipped = Vec::new();
    let mut planned = Vec::new();

    loop {
        let mut wave = Vec::new();
        for (id, spec) in &effective_specs {
            if processed.contains(id) {
                continue;
            }
            if !spec.enabled || !spec.applies_to_os(current_os) {
                skipped.push(id.to_string());
                planned.push(SyncPlanItem {
                    id: id.to_string(),
                    action: "skip".to_string(),
                    detail: if !spec.enabled {
                        "disabled".to_string()
                    } else {
                        "os mismatch".to_string()
                    },
                });
                processed.insert(id.clone());
                continue;
            }
            wave.push((id.clone(), spec.clone()));
        }
        if wave.is_empty() {
            break;
        }

        let mut next_discovered = Vec::new();
        for (id, spec) in wave {
            with_stage(sink, id.as_str(), "plan", || {
                let (effective_root, is_dev) =
                    resolve_effective_plugin_root(paths, &cfg, &id, &spec)?;
                let is_local = is_dev || spec.source.is_local();
                if is_local {
                    if !effective_root.is_dir() {
                        let kind = if is_dev { "dev override" } else { "local" };
                        return Err(RexipeError::Config(format!(
                            "{kind} plugin '{id}' directory does not exist: {}",
                            effective_root.display()
                        )));
                    }
                    let resolved = registry.resolve(
                        &id,
                        &spec,
                        &effective_root,
                        &paths.plugin_data_dir(&id),
                        &config_dir,
                    )?;
                    check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                    let mut actions = Vec::new();
                    if let Some(asset) = &resolved.release_asset {
                        if !asset.dest.is_file() {
                            actions.push(format!("download asset {}", asset.dest.display()));
                        }
                    }
                    let item = SyncPlanItem {
                        id: id.to_string(),
                        action: if actions.is_empty() {
                            "up_to_date".to_string()
                        } else {
                            "download_asset".to_string()
                        },
                        detail: if actions.is_empty() {
                            if is_dev { "dev" } else { "local" }.to_string()
                        } else {
                            actions.join(", ")
                        },
                    };
                    let detail = format!("{}: {}", item.action, item.detail);
                    planned.push(item);
                    resolved_versions.insert(id.clone(), String::new());
                    merge_transitive_deps(
                        &id,
                        &resolved.transitive_deps,
                        &mut effective_specs,
                        &mut next_discovered,
                        &resolved_versions,
                    )?;
                    processed.insert(id.clone());
                    synced.push(id.to_string());
                    return Ok(((), detail));
                }

                let repo_dir = paths.store_dir().join(id.as_str());
                let locked_entry = lockfile.find(&id);
                if locked && locked_entry.is_none() {
                    return Err(RexipeError::Drift(format!(
                        "plugin '{id}' is missing from {} under --locked mode",
                        paths.lockfile_path.display()
                    )));
                }
                if let Some(entry) = locked_entry {
                    if entry.source != spec.source {
                        return Err(RexipeError::Drift(format!(
                            "plugin '{id}' source changed ({} vs locked {}); run update or lock",
                            spec.source, entry.source
                        )));
                    }
                }
                let declared = spec.target();
                if locked {
                    if let Some(entry) = locked_entry {
                        let mismatch = match &entry.target {
                            Some(target) => target != &declared,
                            None => {
                                repo_dir.exists()
                                    && !lock_target_matches(entry, &declared, &repo_dir)?
                            }
                        };
                        if mismatch {
                            return Err(RexipeError::Drift(format!(
                                "plugin '{id}' target changed ({} -> {}); run sync without --locked",
                                legacy_target_label(entry),
                                declared
                            )));
                        }
                    }
                }

                if GitRunner::checkout_missing(&repo_dir) {
                    let item = SyncPlanItem {
                        id: id.to_string(),
                        action: "clone".to_string(),
                        detail: match locked_entry {
                            Some(entry) => {
                                format!("clone and checkout {}", short_rev(&entry.rev))
                            }
                            None => format!("clone {} and lock", spec.source),
                        },
                    };
                    let detail = format!("{}: {}", item.action, item.detail);
                    planned.push(item);
                    if let Some(entry) = locked_entry {
                        resolved_versions.insert(id.clone(), entry.resolved_version.clone());
                    }
                    processed.insert(id.clone());
                    synced.push(id.to_string());
                    return Ok(((), detail));
                }

                let head = GitRunner::validate_checkout(&repo_dir)?;
                let mut details = Vec::new();
                let mut action = "up_to_date".to_string();
                let mut target_changed = false;
                let resolved_label = if let Some(entry) = locked_entry {
                    let matches = lock_target_matches(entry, &declared, &repo_dir)?;
                    if locked && !matches {
                        return Err(RexipeError::Drift(format!(
                            "plugin '{id}' target changed ({} -> {}); run sync without --locked",
                            legacy_target_label(entry),
                            declared
                        )));
                    }
                    if matches {
                        if head != entry.rev {
                            action = "checkout".to_string();
                            details.push(format!(
                                "checkout {} -> {}",
                                short_rev(&head),
                                short_rev(&entry.rev)
                            ));
                        }
                        entry.resolved_version.clone()
                    } else {
                        target_changed = true;
                        let (target_ref, label) = GitRunner::resolve_target(&repo_dir, &declared)?;
                        let new_rev = GitRunner::rev_parse(&repo_dir, &target_ref)?;
                        action = "checkout".to_string();
                        details.push(format!(
                            "target {} -> {}: checkout {} -> {}",
                            legacy_target_label(entry),
                            declared,
                            short_rev(&head),
                            short_rev(&new_rev)
                        ));
                        label
                    }
                } else {
                    let (target_ref, label) = GitRunner::resolve_target(&repo_dir, &declared)?;
                    action = "lock".to_string();
                    details.push(format!(
                        "resolve {target_ref} ({label}) and write lock entry"
                    ));
                    label
                };
                resolved_versions.insert(id.clone(), resolved_label);

                let resolved = registry.resolve(
                    &id,
                    &spec,
                    &effective_root,
                    &paths.plugin_data_dir(&id),
                    &config_dir,
                )?;
                check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                if let Some(entry) = locked_entry {
                    if !target_changed {
                        let tree_hash = compute_git_tree_hash(&repo_dir, spec.source.subdir())?;
                        if locked && entry.tree_hash != tree_hash {
                            return Err(RexipeError::Drift(format!(
                                "tree_hash mismatch for plugin '{id}': expected {}, got {tree_hash}",
                                entry.tree_hash
                            )));
                        }
                        let mut cloned_entry = entry.clone();
                        let mut dummy_dirty = false;
                        reconcile_plugin_lock(
                            &id,
                            locked,
                            &mut cloned_entry,
                            &resolved,
                            &mut dummy_dirty,
                        )?;
                        let readiness = evaluate_build_readiness(
                            &resolved,
                            Some(entry),
                            Some(&entry.rev),
                            false,
                        )?;
                        if readiness.needs_build() {
                            if action == "up_to_date" {
                                action = "needs_build".to_string();
                            }
                            if !readiness.missing_outputs.is_empty() {
                                details.push(format!(
                                    "build required before loading (missing outputs: {})",
                                    readiness.missing_outputs.join(", ")
                                ));
                            } else {
                                details.push("build required before loading".to_string());
                            }
                        }
                    } else if resolved.has_build() {
                        details.push("build may be required after target change".to_string());
                    }
                } else if resolved.has_build() {
                    details.push("build required before loading".to_string());
                }
                if let Some(asset) = &resolved.release_asset {
                    if !asset.dest.is_file() {
                        if action == "up_to_date" {
                            action = "download_asset".to_string();
                        }
                        details.push(format!("download asset {}", asset.dest.display()));
                    }
                }

                let item = SyncPlanItem {
                    id: id.to_string(),
                    action,
                    detail: if details.is_empty() {
                        format!("at {}", short_rev(&head))
                    } else {
                        details.join("; ")
                    },
                };
                let detail = format!("{}: {}", item.action, item.detail);
                planned.push(item);

                merge_transitive_deps(
                    &id,
                    &resolved.transitive_deps,
                    &mut effective_specs,
                    &mut next_discovered,
                    &resolved_versions,
                )?;
                processed.insert(id.clone());
                synced.push(id.to_string());
                Ok(((), detail))
            })?;
        }

        for (dep_id, dep_spec) in next_discovered {
            effective_specs.insert(dep_id, dep_spec);
        }
    }

    Ok(SyncReport {
        synced,
        skipped,
        manifest_path: paths.manifest_path(),
        reloaded: false,
        dry_run: true,
        planned,
        pending_builds: Vec::new(),
    })
}

pub(super) fn sync_inner(
    paths: &RuntimePaths,
    locked: bool,
    no_reload: bool,
    prune_lock_ids: &[PluginId],
    backup: &mut GenerationBackup,
    history_op: HistoryOperation,
    history_detail: Option<String>,
) -> Result<SyncReport, RexipeError> {
    let mut sink = NoopSink;
    sync_inner_with_sink(
        paths,
        locked,
        no_reload,
        prune_lock_ids,
        backup,
        &mut sink,
        history_op,
        history_detail,
    )
}

#[allow(clippy::too_many_arguments)]
fn sync_inner_with_sink(
    paths: &RuntimePaths,
    locked: bool,
    no_reload: bool,
    prune_lock_ids: &[PluginId],
    backup: &mut GenerationBackup,
    sink: &mut dyn ProgressSink,
    history_op: HistoryOperation,
    history_detail: Option<String>,
) -> Result<SyncReport, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let existing_lock = load_lockfile(&paths.lockfile_path)?;
    if locked && existing_lock.is_none() {
        return Err(RexipeError::Drift(format!(
            "--locked requires an existing lockfile at {}",
            paths.lockfile_path.display()
        )));
    }

    let mut lockfile = existing_lock.unwrap_or_default();
    let mut lock_dirty = false;
    for prune_id in prune_lock_ids {
        if lockfile.remove(prune_id) {
            lock_dirty = true;
        }
    }
    let registry = AdapterRegistry::default();
    let current_os = TargetOs::current();
    let current_api = detect_rex_api_revision();
    let config_dir = paths.config_dir();

    fs::create_dir_all(paths.store_dir()).map_err(|source| RexipeError::Io {
        path: paths.store_dir(),
        source,
    })?;
    cleanup_stale_clone_staging_dirs(&paths.store_dir(), None);

    let mut effective_specs: BTreeMap<PluginId, UserPluginSpec> = cfg.plugins.clone();
    let mut transitive_ids: BTreeSet<PluginId> = BTreeSet::new();
    let mut processed: BTreeSet<PluginId> = BTreeSet::new();
    let mut resolved_versions: BTreeMap<PluginId, String> = BTreeMap::new();
    let mut resolved_plugins: Vec<ResolvedPlugin> = Vec::new();
    let mut synced = Vec::new();
    let mut skipped = Vec::new();

    loop {
        let mut wave: Vec<(PluginId, UserPluginSpec)> = Vec::new();
        for (id, spec) in &effective_specs {
            if processed.contains(id) {
                continue;
            }
            if !spec.enabled || !spec.applies_to_os(current_os) {
                skipped.push(id.to_string());
                processed.insert(id.clone());
                continue;
            }
            wave.push((id.clone(), spec.clone()));
        }
        if wave.is_empty() {
            break;
        }

        let mut git_tasks: Vec<(PluginId, String, PathBuf, bool)> = Vec::new();
        for (id, spec) in &wave {
            let (effective_root, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
            let is_local = is_dev || spec.source.is_local();
            if is_local {
                if !effective_root.is_dir() {
                    let kind = if is_dev { "dev override" } else { "local" };
                    return Err(RexipeError::Config(format!(
                        "{kind} plugin '{id}' directory does not exist: {}",
                        effective_root.display()
                    )));
                }
                continue;
            }

            let repo_dir = paths.store_dir().join(id.as_str());
            let locked_entry = lockfile.find(id);
            if locked && locked_entry.is_none() {
                return Err(RexipeError::Drift(format!(
                    "plugin '{id}' is missing from {} under --locked mode",
                    paths.lockfile_path.display()
                )));
            }
            if let Some(entry) = locked_entry {
                if entry.source != spec.source {
                    return Err(RexipeError::Drift(format!(
                        "plugin '{id}' source changed ({} vs locked {}); run update or lock",
                        spec.source, entry.source
                    )));
                }
            }
            let declared = spec.target();
            if locked {
                if let Some(entry) = locked_entry {
                    let mismatch = match &entry.target {
                        Some(target) => target != &declared,
                        None => {
                            repo_dir.exists() && !lock_target_matches(entry, &declared, &repo_dir)?
                        }
                    };
                    if mismatch {
                        return Err(RexipeError::Drift(format!(
                            "plugin '{id}' target changed ({} -> {}); run sync without --locked",
                            legacy_target_label(entry),
                            declared
                        )));
                    }
                }
            }

            if GitRunner::checkout_missing(&repo_dir) {
                let url = spec.source.clone_url().ok_or_else(|| {
                    RexipeError::Runtime(format!("missing clone url for plugin '{id}'"))
                })?;
                git_tasks.push((id.clone(), url, repo_dir, false));
            } else if let Some(entry) = locked_entry {
                let head = GitRunner::validate_checkout(&repo_dir)?;
                if locked {
                    if head != entry.rev {
                        git_tasks.push((id.clone(), String::new(), repo_dir, true));
                    }
                } else if !lock_target_matches(entry, &declared, &repo_dir)? || head != entry.rev {
                    // Changed declaration target or drifted checkout: fetch so the
                    // new target (or locked rev) resolves against current remote refs.
                    git_tasks.push((id.clone(), String::new(), repo_dir, true));
                }
            } else {
                GitRunner::validate_checkout(&repo_dir)?;
                // New lock on an existing checkout: resolve against fresh remote refs.
                git_tasks.push((id.clone(), String::new(), repo_dir, true));
            }
        }

        run_git_tasks_with_sink(git_tasks, sink)?;

        let mut next_discovered: Vec<(PluginId, UserPluginSpec)> = Vec::new();
        for (id, spec) in wave {
            let plugin_data_dir = paths.plugin_data_dir(&id);
            fs::create_dir_all(&plugin_data_dir).map_err(|source| RexipeError::Io {
                path: plugin_data_dir.clone(),
                source,
            })?;

            let (effective_root, is_dev) = resolve_effective_plugin_root(paths, &cfg, &id, &spec)?;
            let is_local = is_dev || spec.source.is_local();
            let declared = spec.target();
            let mut target_changed = false;
            let mut resolved_version_label = String::new();
            let root = if is_local {
                effective_root
            } else {
                let repo_dir = paths.store_dir().join(id.as_str());
                let locked_entry = lockfile.find(&id).cloned();

                if let Some(entry) = &locked_entry {
                    let matches = lock_target_matches(entry, &declared, &repo_dir)?;
                    if locked && !matches {
                        return Err(RexipeError::Drift(format!(
                            "plugin '{id}' target changed ({} -> {}); run sync without --locked",
                            legacy_target_label(entry),
                            declared
                        )));
                    }
                    if matches {
                        if transitive_ids.contains(&id) {
                            if let Some(req) = &spec.version {
                                if !req
                                    .matches_resolved_version(&entry.resolved_version)
                                    .map_err(RexipeError::Config)?
                                {
                                    return Err(RexipeError::Config(format!(
                                        "dependency version conflict for '{id}': locked version '{}' does not satisfy '{req}'",
                                        entry.resolved_version
                                    )));
                                }
                            }
                        }
                        with_stage(sink, id.as_str(), "checkout", || {
                            backup.checkout(&repo_dir, &entry.rev)?;
                            Ok(((), format!("rev {}", short_rev(&entry.rev))))
                        })?;
                        resolved_version_label = entry.resolved_version.clone();
                    } else {
                        target_changed = true;
                        let (_, label) = with_stage(sink, id.as_str(), "checkout", || {
                            let (target_ref, label) =
                                GitRunner::resolve_target(&repo_dir, &declared)?;
                            backup.checkout(&repo_dir, &target_ref)?;
                            Ok((
                                (target_ref.clone(), label.clone()),
                                format!("{label} ({})", short_rev(&target_ref)),
                            ))
                        })?;
                        resolved_version_label = label;
                    }
                } else {
                    let (_, label) = with_stage(sink, id.as_str(), "checkout", || {
                        let (target_ref, label) = GitRunner::resolve_target(&repo_dir, &declared)?;
                        backup.checkout(&repo_dir, &target_ref)?;
                        Ok((
                            (target_ref.clone(), label.clone()),
                            format!("{label} ({})", short_rev(&target_ref)),
                        ))
                    })?;
                    resolved_version_label = label;
                }

                effective_root
            };

            let resolved = with_stage(sink, id.as_str(), "verify", || {
                let mut resolved =
                    registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
                check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                let build_hash = compute_build_steps_hash(resolved.build_steps());
                let detail;

                if !is_local {
                    let repo_dir = paths.store_dir().join(id.as_str());
                    let rev = GitRunner::rev_parse_head(&repo_dir)?;
                    let tree_hash = compute_git_tree_hash(&repo_dir, spec.source.subdir())?;
                    resolved.checkout_dir = repo_dir.clone();
                    resolved.commit = Some(rev.clone());

                    if let Some(mut entry) = lockfile.find(&id).cloned() {
                        if locked && entry.tree_hash != tree_hash {
                            return Err(RexipeError::Drift(format!(
                                "tree_hash mismatch for plugin '{id}': expected {}, got {tree_hash}",
                                entry.tree_hash
                            )));
                        }
                        if target_changed {
                            let new_entry = LockedPlugin {
                                id: id.clone(),
                                source: spec.source.clone(),
                                subdir: spec.source.subdir().unwrap_or("").to_string(),
                                adapter: resolved.adapter,
recipe_hash: resolved.recipe_hash.clone(),
                                resolved_version: resolved_version_label.clone(),
                                rev: rev.clone(),
                                tree_hash: tree_hash.clone(),
                                build_cmd_hash: build_hash.clone(),
                                built_rev: if build_hash.is_empty() {
                                    rev.clone()
                                } else {
                                    String::new()
                                },
                                release_assets: resolved.release_asset_hashes.clone(),
                                target: Some(declared.clone()),
                            };
                            let readiness = evaluate_build_readiness(
                                &resolved,
                                Some(&new_entry),
                                Some(&rev),
                                false,
                            )?;
                            resolved.ready = readiness.is_ready();
                            lockfile.upsert(new_entry);
                            lock_dirty = true;
                        } else {
                            let mut entry_dirty = false;
                            reconcile_plugin_lock(
                                &id,
                                locked,
                                &mut entry,
                                &resolved,
                                &mut entry_dirty,
                            )?;
                            if !locked && entry.build_cmd_hash != build_hash {
                                entry.build_cmd_hash = build_hash.clone();
                                if build_hash.is_empty() {
                                    entry.built_rev = rev.clone();
                                } else {
                                    entry.built_rev.clear();
                                }
                                entry_dirty = true;
                            }
                            if entry.target.is_none() && !locked {
                                entry.target = Some(declared.clone());
                                entry_dirty = true;
                            }
                            if entry_dirty {
                                lockfile.upsert(entry.clone());
                                lock_dirty = true;
                            }
                            let readiness = evaluate_build_readiness(
                                &resolved,
                                Some(&entry),
                                Some(&rev),
                                false,
                            )?;
                            resolved.ready = readiness.is_ready();
                        }
                    } else {
                        let new_entry = LockedPlugin {
                            id: id.clone(),
                            source: spec.source.clone(),
                            subdir: spec.source.subdir().unwrap_or("").to_string(),
                            adapter: resolved.adapter,
recipe_hash: resolved.recipe_hash.clone(),
                            resolved_version: resolved_version_label.clone(),
                            rev: rev.clone(),
                            tree_hash: tree_hash.clone(),
                            build_cmd_hash: build_hash.clone(),
                            built_rev: if build_hash.is_empty() {
                                rev.clone()
                            } else {
                                String::new()
                            },
                            release_assets: resolved.release_asset_hashes.clone(),
                            target: Some(declared.clone()),
                        };
                        let readiness = evaluate_build_readiness(
                            &resolved,
                            Some(&new_entry),
                            Some(&rev),
                            false,
                        )?;
                        resolved.ready = readiness.is_ready();
                        lockfile.upsert(new_entry);
                        lock_dirty = true;
                    }
                    detail = format!("rev {} tree {}", short_rev(&rev), short_rev(&tree_hash));
                } else if is_dev {
                    detail = "dev override".to_string();
                } else {
                    detail = "local source".to_string();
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

            resolved_versions.insert(id.clone(), resolved_version_label);
            merge_transitive_deps(
                &id,
                &resolved.transitive_deps,
                &mut effective_specs,
                &mut next_discovered,
                &resolved_versions,
            )?;

            processed.insert(id.clone());
            synced.push(id.to_string());
            resolved_plugins.push(resolved);
        }

        for (dep_id, dep_spec) in next_discovered {
            transitive_ids.insert(dep_id.clone());
            effective_specs.insert(dep_id, dep_spec);
        }
    }

    let new_lock_text = if lock_dirty && !locked {
        Some(lockfile.to_toml_string().map_err(RexipeError::Runtime)?)
    } else {
        None
    };

    let pending_builds = super::build::pending_builds(&resolved_plugins);
    let skipped_ids = skipped_plugin_ids(&cfg, current_os);
    let reloaded = commit_generation_and_reload(
        backup,
        paths,
        &cfg,
        resolved_plugins,
        &skipped_ids,
        new_lock_text.as_deref(),
        no_reload,
        history_op,
        history_detail,
    )?;

    Ok(SyncReport {
        synced,
        skipped,
        manifest_path: paths.manifest_path(),
        reloaded,
        dry_run: false,
        planned: Vec::new(),
        pending_builds,
    })
}
