use super::paths::{
    is_config_readonly, load_lockfile, load_user_config, read_optional,
    resolve_effective_plugin_root, RuntimePaths,
};
use super::transaction::{find_plugin_declaration_file, GenerationBackup};
use super::update::{update, ExactTarget, UpdateSelection};
use crate::adapter::{effective_build_steps, AdapterRegistry};
use crate::build_state::evaluate_build_readiness;
use crate::config_edit::{set_and_verify_plugin_target, TargetDeclarationUndo};
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::GitRunner;
use crate::model::config::{TargetOs, UserConfig, UserPluginSpec, DEFAULT_HISTORY_LIMIT};
use crate::model::history::{
    DeclarationTargetChange, HistoryEntry, HistoryFile, HistoryOperation, HistoryOutcome,
    HistoryPluginChange,
};
use crate::model::lockfile::{LockedPlugin, Lockfile};
use crate::model::plugin_manifest::NativePluginManifest;
use crate::model::source::{PluginId, VersionSpec, VersionTarget};
use crate::progress::{NoopSink, ProgressSink};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryWarning {
    pub path: PathBuf,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_backup: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryReport {
    pub path: PathBuf,
    pub limit: usize,
    pub entries: Vec<HistoryEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<HistoryWarning>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreDeclarationPlan {
    pub declaration: PathBuf,
    pub from: VersionTarget,
    pub to: VersionTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePlan {
    pub history_id: u64,
    pub plugin_id: PluginId,
    pub source: String,
    pub current_rev: String,
    pub current_version: String,
    pub target_rev: String,
    pub target_version: String,
    pub target_lock: LockedPlugin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_edit: Option<RestoreDeclarationPlan>,
    pub needs_build: bool,
    pub affected_plugins: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub history_id: u64,
    pub plugin_id: String,
    pub old_rev: String,
    pub new_rev: String,
    pub resolved_version: String,
    pub declaration_edited: Option<PathBuf>,
    pub needs_build: bool,
    pub reloaded: bool,
}

fn unix_timestamp_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn history_limit_for(paths: &RuntimePaths) -> usize {
    load_user_config(&paths.config_path)
        .map(|cfg| cfg.settings.history_limit)
        .unwrap_or(DEFAULT_HISTORY_LIMIT)
}

fn next_corrupt_backup_path(history_path: &Path) -> PathBuf {
    let ts = unix_timestamp_now();
    let parent = history_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = history_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("history.json");
    for seq in 0u32..1000 {
        let candidate = if seq == 0 {
            parent.join(format!("{stem}.corrupt-{ts}"))
        } else {
            parent.join(format!("{stem}.corrupt-{ts}-{seq}"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}.corrupt-{ts}-overflow"))
}

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>, RexipeError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(RexipeError::Io {
            path: path.into(),
            source,
        }),
    }
}

fn load_history_file_readonly(
    paths: &RuntimePaths,
) -> Result<(HistoryFile, Option<HistoryWarning>), RexipeError> {
    let path = paths.history_path();
    let Some(raw_bytes) = read_optional_bytes(&path)? else {
        return Ok((HistoryFile::default(), None));
    };
    let parsed = std::str::from_utf8(&raw_bytes)
        .map_err(|err| format!("invalid UTF-8: {err}"))
        .and_then(HistoryFile::parse_json);
    match parsed {
        Ok(file) => Ok((file, None)),
        Err(err) => Ok((
            HistoryFile::default(),
            Some(HistoryWarning {
                path,
                message: format!("malformed history file: {err}"),
                preserved_backup: None,
            }),
        )),
    }
}

pub(super) struct GenerationChange<'a> {
    pub operation: HistoryOperation,
    pub old_lock: &'a Lockfile,
    pub new_lock: &'a Lockfile,
    pub target_edits: &'a [TargetDeclarationUndo],
    pub ready_plugins: &'a BTreeSet<PluginId>,
    pub reloaded: bool,
    pub detail: Option<String>,
}

pub(super) fn record_history_in_backup(
    backup: &mut GenerationBackup,
    paths: &RuntimePaths,
    limit: usize,
    change: GenerationChange<'_>,
) -> Result<Option<u64>, RexipeError> {
    let changes = compute_lock_deltas(
        change.old_lock,
        change.new_lock,
        change.target_edits,
        change.ready_plugins,
    );
    if changes.is_empty() {
        return Ok(None);
    }

    let path = paths.history_path();
    let mut history = match read_optional_bytes(&path)? {
        None => HistoryFile::default(),
        Some(raw_bytes) => {
            let parsed = std::str::from_utf8(&raw_bytes)
                .map_err(|err| format!("invalid UTF-8: {err}"))
                .and_then(HistoryFile::parse_json);
            match parsed {
                Ok(parsed) => parsed,
                Err(_) => {
                    let corrupt_backup = next_corrupt_backup_path(&path);
                    backup.replace_bytes(corrupt_backup, Some(&raw_bytes), None)?;
                    HistoryFile::default()
                }
            }
        }
    };

    let entry = HistoryEntry {
        id: 0,
        timestamp_unix: unix_timestamp_now(),
        operation: change.operation,
        outcome: HistoryOutcome::Committed,
        detail: change.detail,
        reloaded: change.reloaded,
        changes,
    };
    let entry_id = history.append(entry, limit);
    let json = history.to_json_string()?;
    backup.replace(path, Some(&json), None)?;
    Ok(Some(entry_id))
}

pub(super) fn mark_history_cleanup_failed(
    paths: &RuntimePaths,
    entry_id: u64,
    detail: String,
) -> Result<(), RexipeError> {
    let path = paths.history_path();
    let Some(raw) = read_optional(&path)? else {
        return Ok(());
    };
    let Ok(mut history) = HistoryFile::parse_json(&raw) else {
        return Ok(());
    };
    let Some(entry) = history
        .entries
        .iter_mut()
        .find(|entry| entry.id == entry_id)
    else {
        return Ok(());
    };
    entry.outcome = HistoryOutcome::CommittedCleanupFailed;
    entry.detail = Some(detail);
    let json = history.to_json_string()?;
    crate::fs_util::write_file_atomic(&path, &json)
}

fn compute_lock_deltas(
    old_lock: &Lockfile,
    new_lock: &Lockfile,
    target_edits: &[TargetDeclarationUndo],
    ready_plugins: &BTreeSet<PluginId>,
) -> Vec<HistoryPluginChange> {
    let old_by_id: BTreeMap<&PluginId, &LockedPlugin> = old_lock
        .plugin
        .iter()
        .map(|entry| (&entry.id, entry))
        .collect();
    let new_by_id: BTreeMap<&PluginId, &LockedPlugin> = new_lock
        .plugin
        .iter()
        .map(|entry| (&entry.id, entry))
        .collect();
    let edits_by_id: BTreeMap<&PluginId, &TargetDeclarationUndo> =
        target_edits.iter().map(|edit| (&edit.id, edit)).collect();

    let mut all_ids: BTreeSet<&PluginId> = BTreeSet::new();
    all_ids.extend(old_by_id.keys().copied());
    all_ids.extend(new_by_id.keys().copied());
    all_ids.extend(edits_by_id.keys().copied());

    let mut changes = Vec::new();
    for id in all_ids {
        let old_entry = old_by_id.get(id).copied();
        let new_entry = new_by_id.get(id).copied();
        let edit = edits_by_id.get(id).copied();
        if old_entry == new_entry && edit.is_none() {
            continue;
        }
        let declaration_change = edit.map(|undo| DeclarationTargetChange {
            declaration: undo.declaration.clone(),
            before: undo.before.clone(),
            after: undo.expected_after.clone(),
        });
        let needs_build = new_entry
            .is_some_and(|entry| !entry.build_cmd_hash.is_empty() && !ready_plugins.contains(id));
        changes.push(HistoryPluginChange {
            id: id.clone(),
            old_lock: old_entry.cloned(),
            new_lock: new_entry.cloned(),
            declaration_change,
            needs_build,
        });
    }
    changes
}

pub fn cmd_history(
    paths: &RuntimePaths,
    plugin_filter: Option<&str>,
    limit_override: Option<usize>,
) -> Result<HistoryReport, RexipeError> {
    let filter_id = plugin_filter.map(PluginId::new).transpose()?;
    let limit = history_limit_for(paths);
    let (file, warning) = load_history_file_readonly(paths)?;

    let mut entries: Vec<HistoryEntry> = file
        .entries
        .into_iter()
        .rev()
        .filter(|entry| match &filter_id {
            Some(id) => entry.changes.iter().any(|change| &change.id == id),
            None => true,
        })
        .collect();
    if let Some(max) = limit_override {
        entries.truncate(max);
    }

    Ok(HistoryReport {
        path: paths.history_path(),
        limit,
        entries,
        warning,
    })
}

fn find_history_change<'a>(
    file: &'a HistoryFile,
    history_id: u64,
    plugin_id: &PluginId,
) -> Result<(&'a HistoryEntry, &'a HistoryPluginChange), RexipeError> {
    let entry = file
        .entries
        .iter()
        .find(|entry| entry.id == history_id)
        .ok_or_else(|| RexipeError::Drift(format!("history entry #{history_id} not found")))?;
    let change = entry
        .changes
        .iter()
        .find(|change| &change.id == plugin_id)
        .ok_or_else(|| {
            RexipeError::Drift(format!(
                "history entry #{history_id} does not contain a change for plugin '{plugin_id}'"
            ))
        })?;
    Ok((entry, change))
}

fn parse_manifest_at_rev(
    repo: &Path,
    rev: &str,
    subdir: Option<&str>,
    id: &PluginId,
) -> Result<Option<NativePluginManifest>, RexipeError> {
    let clean_sub = subdir
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty());
    let manifest_rel = match clean_sub {
        Some(sub) => format!("{sub}/rexipe.toml"),
        None => "rexipe.toml".to_string(),
    };
    let Some(raw) = GitRunner::show_file_optional(repo, rev, &manifest_rel)? else {
        return Ok(None);
    };
    let manifest = NativePluginManifest::parse_toml(&raw).map_err(|err| {
        RexipeError::Drift(format!(
            "cannot inspect manifest for '{id}' at {}: {err}",
            &rev[..rev.len().min(8)]
        ))
    })?;
    Ok(Some(manifest))
}

fn check_restore_dependencies(
    paths: &RuntimePaths,
    cfg: &UserConfig,
    lock: &Lockfile,
    plugin_id: &PluginId,
    spec: &UserPluginSpec,
    target_lock: &LockedPlugin,
    target_manifest: Option<&NativePluginManifest>,
) -> Result<(), RexipeError> {
    let current_os = TargetOs::current();
    let registry = AdapterRegistry::default();
    let config_dir = paths.config_dir();

    // 1. Check whether any other active plugin constrains `plugin_id`'s version or source.
    for (other_id, other_spec) in &cfg.plugins {
        if other_id == plugin_id || !other_spec.enabled || !other_spec.applies_to_os(current_os) {
            continue;
        }
        let (other_root, _) = resolve_effective_plugin_root(paths, cfg, other_id, other_spec)?;
        if !other_root.is_dir() {
            continue;
        }
        let Ok(resolved) = registry.resolve(
            other_id,
            other_spec,
            &other_root,
            &paths.plugin_data_dir(other_id),
            &config_dir,
        ) else {
            continue;
        };
        if let Some(dep_req) = resolved.transitive_deps.get(plugin_id) {
            if dep_req.source != target_lock.source {
                return Err(RexipeError::Config(format!(
                    "cannot restore '{plugin_id}': plugin '{other_id}' requires source '{}' instead of '{}'",
                    dep_req.source, target_lock.source
                )));
            }
            if let Some(ver_req) = &dep_req.version {
                if !ver_req
                    .matches_resolved_version(&target_lock.resolved_version)
                    .map_err(RexipeError::Config)?
                {
                    return Err(RexipeError::Config(format!(
                        "cannot restore '{plugin_id}' to '{}': plugin '{other_id}' requires '{ver_req}'",
                        target_lock.resolved_version
                    )));
                }
            }
        }
    }

    // 2. Check dependencies declared by the target commit of `plugin_id`.
    if let Some(manifest) = target_manifest {
        let mut active_ids: BTreeSet<&PluginId> = cfg
            .plugins
            .iter()
            .filter(|(_, s)| s.enabled && s.applies_to_os(current_os))
            .map(|(id, _)| id)
            .collect();
        for entry in &lock.plugin {
            let repo = paths.store_dir().join(entry.id.as_str());
            if repo.is_dir() {
                active_ids.insert(&entry.id);
            }
        }

        for req_id in &manifest.requires.plugins {
            if req_id == plugin_id {
                return Err(RexipeError::Config(format!(
                    "cannot restore '{plugin_id}': target commit declares a self-dependency"
                )));
            }
            if !active_ids.contains(req_id) && !manifest.dependencies.contains_key(req_id) {
                return Err(RexipeError::Config(format!(
                    "cannot restore '{plugin_id}': target commit requires missing or disabled plugin '{req_id}'"
                )));
            }
        }

        for (dep_id, dep_spec) in &manifest.dependencies {
            if let Some(declared_dep) = cfg.plugins.get(dep_id) {
                if !declared_dep.enabled || !declared_dep.applies_to_os(current_os) {
                    return Err(RexipeError::Config(format!(
                        "cannot restore '{plugin_id}': dependency '{dep_id}' is disabled or skipped on this OS"
                    )));
                }
                if declared_dep.source != dep_spec.source {
                    return Err(RexipeError::Config(format!(
                        "cannot restore '{plugin_id}': dependency '{dep_id}' source '{}' conflicts with installed '{}'",
                        dep_spec.source, declared_dep.source
                    )));
                }
                if let Some(req) = &dep_spec.version {
                    if let Some(locked_dep) = lock.find(dep_id) {
                        if !req
                            .matches_resolved_version(&locked_dep.resolved_version)
                            .map_err(RexipeError::Config)?
                        {
                            return Err(RexipeError::Config(format!(
                                "cannot restore '{plugin_id}': dependency '{dep_id}' is locked at '{}', which does not satisfy '{req}' (refusing to move '{dep_id}' silently)",
                                locked_dep.resolved_version
                            )));
                        }
                    } else if declared_dep.branch.is_none() {
                        if let Some(decl_ver) = &declared_dep.version {
                            if decl_ver.combine(req).is_err() {
                                return Err(RexipeError::Config(format!(
                                    "cannot restore '{plugin_id}': dependency '{dep_id}' declared version '{decl_ver}' conflicts with required '{req}'"
                                )));
                            }
                        }
                    }
                }
                continue;
            }

            // Transitive dependency: must already be installed & locked at a compatible revision
            // so restoring plugin A never installs or moves plugin B unseen.
            let Some(locked_dep) = lock.find(dep_id) else {
                return Err(RexipeError::Config(format!(
                    "cannot restore '{plugin_id}': target commit requires installing dependency '{dep_id}' (refusing to add or modify other plugins)"
                )));
            };
            let dep_repo = paths.store_dir().join(dep_id.as_str());
            if !dep_repo.is_dir() {
                return Err(RexipeError::Config(format!(
                    "cannot restore '{plugin_id}': dependency '{dep_id}' checkout is missing (refusing to install other plugins)"
                )));
            }
            if locked_dep.source != dep_spec.source {
                return Err(RexipeError::Config(format!(
                    "cannot restore '{plugin_id}': dependency '{dep_id}' source '{}' conflicts with locked '{}'",
                    dep_spec.source, locked_dep.source
                )));
            }
            if let Some(req) = &dep_spec.version {
                if !req
                    .matches_resolved_version(&locked_dep.resolved_version)
                    .map_err(RexipeError::Config)?
                {
                    return Err(RexipeError::Config(format!(
                        "cannot restore '{plugin_id}': dependency '{dep_id}' is locked at '{}', which does not satisfy '{req}' (refusing to move '{dep_id}' silently)",
                        locked_dep.resolved_version
                    )));
                }
            }
        }
    }

    // 3. Check user-declared deps on plugin_id still exist.
    for req_id in &spec.deps {
        if let Some(dep_spec) = cfg.plugins.get(req_id) {
            if !dep_spec.enabled || !dep_spec.applies_to_os(current_os) {
                return Err(RexipeError::Config(format!(
                    "cannot restore '{plugin_id}': declared dependency '{req_id}' is disabled or skipped"
                )));
            }
        } else if lock.find(req_id).is_none() {
            return Err(RexipeError::Config(format!(
                "cannot restore '{plugin_id}': declared dependency '{req_id}' is missing"
            )));
        }
    }

    Ok(())
}

fn target_satisfied_by_restored(
    declared: &VersionTarget,
    target_lock: &LockedPlugin,
) -> Result<bool, RexipeError> {
    if let Some(recorded_target) = &target_lock.target {
        if recorded_target == declared {
            return Ok(true);
        }
    }
    match declared {
        VersionTarget::Default => Ok(target_lock
            .target
            .as_ref()
            .is_none_or(|t| *t == VersionTarget::Default)),
        VersionTarget::Version(VersionSpec::Semver(req)) => {
            let candidate = target_lock
                .resolved_version
                .trim()
                .strip_prefix('v')
                .unwrap_or(target_lock.resolved_version.trim());
            Ok(semver::Version::parse(candidate).is_ok_and(|ver| req.matches(&ver)))
        }
        VersionTarget::Version(VersionSpec::Ref(r)) => Ok(r == &target_lock.resolved_version
            || r.strip_prefix('v') == target_lock.resolved_version.strip_prefix('v')
            || r == &target_lock.rev),
        VersionTarget::Branch(branch) => Ok(target_lock
            .target
            .as_ref()
            .is_some_and(|t| *t == VersionTarget::Branch(branch.clone()))
            || target_lock.resolved_version == *branch),
    }
}

struct ValidatedRestore {
    plan: RestorePlan,
    declaration_undo: Option<TargetDeclarationUndo>,
}

fn build_and_validate_restore(
    paths: &RuntimePaths,
    history_id: u64,
    plugin_id: &PluginId,
) -> Result<ValidatedRestore, RexipeError> {
    let history_path = paths.history_path();
    let Some(raw_bytes) = read_optional_bytes(&history_path)? else {
        return Err(RexipeError::Drift(format!(
            "no history available at {}",
            history_path.display()
        )));
    };
    let file = std::str::from_utf8(&raw_bytes)
        .map_err(|err| format!("invalid UTF-8: {err}"))
        .and_then(HistoryFile::parse_json)
        .map_err(|err| {
            RexipeError::Drift(format!(
                "history file {} is malformed and cannot be restored from: {err}",
                history_path.display()
            ))
        })?;
    let (_entry, change) = find_history_change(&file, history_id, plugin_id)?;

    let target_lock = change.old_lock.clone().ok_or_else(|| {
        RexipeError::Drift(format!(
            "history entry #{history_id} for '{plugin_id}' has no previous lock entry to restore (initial install)"
        ))
    })?;

    if paths.lockfile_readonly() {
        return Err(RexipeError::Config(format!(
            "cannot restore '{plugin_id}': {} is read-only or a symlink",
            paths.lockfile_path.display()
        )));
    }

    let cfg = load_user_config(&paths.config_path)?;
    let spec = cfg.plugins.get(plugin_id).ok_or_else(|| {
        RexipeError::Config(format!(
            "cannot restore '{plugin_id}': plugin has no direct declaration in {}",
            paths.config_path.display()
        ))
    })?;
    if !spec.enabled {
        return Err(RexipeError::Config(format!(
            "cannot restore '{plugin_id}': plugin is disabled"
        )));
    }
    if !spec.applies_to_os(TargetOs::current()) {
        return Err(RexipeError::Config(format!(
            "cannot restore '{plugin_id}': plugin does not apply to this OS"
        )));
    }
    if spec.pin {
        return Err(RexipeError::Config(format!(
            "cannot restore '{plugin_id}': plugin is pinned; unpin it before restoring"
        )));
    }
    if spec.source.is_local() {
        return Err(RexipeError::Config(format!(
            "cannot restore '{plugin_id}': local path sources are not tracked in history"
        )));
    }
    let (_, is_dev) = resolve_effective_plugin_root(paths, &cfg, plugin_id, spec)?;
    if is_dev {
        return Err(RexipeError::Config(format!(
            "cannot restore '{plugin_id}': dev overrides are not restored from history"
        )));
    }
    if spec.source != target_lock.source {
        return Err(RexipeError::Drift(format!(
            "cannot restore '{plugin_id}': source changed from '{}' to '{}'",
            target_lock.source, spec.source
        )));
    }

    let lock = load_lockfile(&paths.lockfile_path)?.ok_or_else(|| {
        RexipeError::Drift(format!(
            "missing lockfile at {}; run sync first",
            paths.lockfile_path.display()
        ))
    })?;
    let current_lock = lock.find(plugin_id).ok_or_else(|| {
        RexipeError::Drift(format!(
            "plugin '{plugin_id}' is missing from lockfile; run sync first"
        ))
    })?;
    if current_lock.source != target_lock.source {
        return Err(RexipeError::Drift(format!(
            "cannot restore '{plugin_id}': lockfile source '{}' differs from historical source '{}'",
            current_lock.source, target_lock.source
        )));
    }

    let repo = paths.store_dir().join(plugin_id.as_str());
    if !repo.is_dir() {
        return Err(RexipeError::Drift(format!(
            "cannot restore '{plugin_id}': checkout missing at {}",
            repo.display()
        )));
    }
    if GitRunner::is_dirty(&repo)? {
        return Err(RexipeError::Drift(format!(
            "cannot restore '{plugin_id}': checkout at {} has uncommitted or untracked changes",
            repo.display()
        )));
    }
    let current_head = GitRunner::rev_parse_head(&repo)?;
    if current_head != current_lock.rev {
        return Err(RexipeError::Drift(format!(
            "cannot restore '{plugin_id}': checkout HEAD {} differs from lockfile rev {}; run sync first",
            &current_head[..current_head.len().min(8)],
            &current_lock.rev[..current_lock.rev.len().min(8)]
        )));
    }

    // Ensure target commit is available locally (fetch if needed, but fail cleanly if absent).
    if GitRunner::rev_parse(&repo, &target_lock.rev).is_err() {
        let _ = GitRunner::fetch(&repo);
        GitRunner::rev_parse(&repo, &target_lock.rev).map_err(|_| {
            RexipeError::Drift(format!(
                "cannot restore '{plugin_id}': commit {} is not available in {}",
                &target_lock.rev[..target_lock.rev.len().min(8)],
                repo.display()
            ))
        })?;
    }

    let current_target = spec.target();
    let mut declaration_edit: Option<RestoreDeclarationPlan> = None;
    let mut declaration_undo: Option<TargetDeclarationUndo> = None;
    let mut notes = Vec::new();

    if let Some(decl_change) = &change.declaration_change {
        if decl_change.before != decl_change.after {
            let actual_decl = find_plugin_declaration_file(&paths.config_path, plugin_id)?;
            if actual_decl != decl_change.declaration {
                return Err(RexipeError::Drift(format!(
                    "cannot restore target for '{plugin_id}': declaration moved from {} to {}",
                    decl_change.declaration.display(),
                    actual_decl.display()
                )));
            }
            if is_config_readonly(&actual_decl) {
                return Err(RexipeError::Config(format!(
                    "cannot restore target for '{plugin_id}': {} is read-only or a symlink",
                    actual_decl.display()
                )));
            }
            if current_target != decl_change.after {
                return Err(RexipeError::Drift(format!(
                    "cannot restore target for '{plugin_id}': declaration target was edited from '{}' to '{}'",
                    decl_change.after, current_target
                )));
            }
            declaration_edit = Some(RestoreDeclarationPlan {
                declaration: actual_decl.clone(),
                from: current_target.clone(),
                to: decl_change.before.clone(),
            });
            declaration_undo = Some(TargetDeclarationUndo {
                id: plugin_id.clone(),
                declaration: actual_decl,
                source: spec.source.clone(),
                before: current_target.clone(),
                expected_after: decl_change.before.clone(),
            });
        }
    } else if !target_satisfied_by_restored(&current_target, &target_lock)? {
        // The declaration target changed independently since the history entry was written.
        if let Some(old_target) = &target_lock.target {
            return Err(RexipeError::Drift(format!(
                "cannot restore '{plugin_id}': declaration target was edited to '{}' (historical target was '{}'); update the declaration or restore the target change entry instead",
                current_target, old_target
            )));
        }
        return Err(RexipeError::Drift(format!(
            "cannot restore '{plugin_id}': current declaration target '{}' is incompatible with historical version '{}'",
            current_target, target_lock.resolved_version
        )));
    }

    let (target_manifest, recipe_hash) = if let Some(reference) = &spec.recipe {
        let (manifest, hash) = crate::recipe::load(reference, &paths.config_dir()).map_err(RexipeError::Config)?;
        (Some(manifest), Some(hash))
    } else if spec.adapter == Some(crate::model::ir::AdapterKind::Native) {
        (parse_manifest_at_rev(&repo, &target_lock.rev, spec.source.subdir(), plugin_id)?, None)
    } else {
        (None, None)
    };
    if recipe_hash != target_lock.recipe_hash || spec.adapter.is_some_and(|a| a != target_lock.adapter) {
        return Err(RexipeError::Drift(format!("cannot restore '{plugin_id}': adapter or recipe changed")));
    }

    // Validate rex_api at target commit if present.
    if let Some(manifest) = &target_manifest {
        super::paths::check_plugin_rex_api(
            plugin_id,
            manifest.rex_api.as_deref(),
            crate::rex_api::detect_rex_api_revision(),
        )?;
    }

    // Validate dependency compatibility across installed plugins without moving other plugins.
    check_restore_dependencies(
        paths,
        &cfg,
        &lock,
        plugin_id,
        spec,
        &target_lock,
        target_manifest.as_ref(),
    )?;

    let needs_build = if current_lock.rev == target_lock.rev {
        let (root, _) = resolve_effective_plugin_root(paths, &cfg, plugin_id, spec)?;
        let plugin = AdapterRegistry::default().resolve(
            plugin_id,
            spec,
            &root,
            &paths.plugin_data_dir(plugin_id),
            &paths.config_dir(),
        )?;
        evaluate_build_readiness(&plugin, Some(&target_lock), Some(&target_lock.rev), false)?
            .needs_build()
    } else {
        !effective_build_steps(
            spec,
            target_manifest
                .as_ref()
                .and_then(|manifest| manifest.build.cmd.as_ref()),
        )
        .is_empty()
    };

    if needs_build {
        notes.push("Review pending builds after restore if local outputs are not ready.".into());
    }
    if declaration_edit.is_some() {
        notes.push(
            "Declaration target will be restored while preserving comments and unrelated edits."
                .into(),
        );
    } else {
        notes.push("Declaration target is unchanged; only lockfile, checkout, and manifest for this plugin will move.".into());
    }
    notes.push("No other installed plugins will be moved or installed.".into());

    let plan = RestorePlan {
        history_id,
        plugin_id: plugin_id.clone(),
        source: spec.source.canonical_string(),
        current_rev: current_lock.rev.clone(),
        current_version: current_lock.resolved_version.clone(),
        target_rev: target_lock.rev.clone(),
        target_version: target_lock.resolved_version.clone(),
        target_lock,
        declaration_edit,
        needs_build,
        affected_plugins: vec![plugin_id.to_string()],
        notes,
    };

    Ok(ValidatedRestore {
        plan,
        declaration_undo,
    })
}

pub fn preview_restore(
    paths: &RuntimePaths,
    history_id: u64,
    plugin_id: &str,
) -> Result<RestorePlan, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let plugin = PluginId::new(plugin_id)?;
    Ok(build_and_validate_restore(paths, history_id, &plugin)?.plan)
}

pub fn apply_restore(
    paths: &RuntimePaths,
    expected_plan: &RestorePlan,
    no_reload: bool,
    sink: &mut dyn ProgressSink,
) -> Result<RestoreReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let validated =
        build_and_validate_restore(paths, expected_plan.history_id, &expected_plan.plugin_id)?;
    if validated.plan.source != expected_plan.source
        || validated.plan.current_rev != expected_plan.current_rev
        || validated.plan.target_rev != expected_plan.target_rev
        || validated.plan.target_version != expected_plan.target_version
        || validated.plan.target_lock != expected_plan.target_lock
        || validated.plan.declaration_edit != expected_plan.declaration_edit
        || validated.plan.needs_build != expected_plan.needs_build
    {
        return Err(RexipeError::Drift(
            "restore preview changed since review; preview again".into(),
        ));
    }

    let plan = validated.plan;
    let declaration_undo = validated.declaration_undo;

    let rendered_declaration = match &declaration_undo {
        Some(undo) => {
            let raw = fs::read_to_string(&undo.declaration).map_err(|source| RexipeError::Io {
                path: undo.declaration.clone(),
                source,
            })?;
            let is_fragment = undo.declaration != paths.config_path;
            let updated =
                set_and_verify_plugin_target(&raw, &undo.id, &undo.expected_after, is_fragment)?;
            Some((undo.declaration.clone(), updated, undo.clone()))
        }
        None => None,
    };

    let mut targets = BTreeMap::new();
    targets.insert(
        plan.plugin_id.clone(),
        ExactTarget {
            rev: plan.target_rev.clone(),
            resolved_version: plan.target_version.clone(),
        },
    );

    let declaration_edited = rendered_declaration
        .as_ref()
        .map(|(path, _, _)| path.clone());

    let report = GenerationBackup::run(|backup| {
        if let Some((decl_path, updated, undo)) = rendered_declaration {
            backup.replace(decl_path, Some(&updated), None)?;
            if undo.before != undo.expected_after {
                backup.record_target_edit(undo);
            }
        }
        backup.set_history_context(
            HistoryOperation::Restore,
            Some(format!(
                "restore {} from #{}",
                plan.plugin_id, plan.history_id
            )),
        );
        update(
            paths,
            UpdateSelection::Exact(&targets),
            no_reload,
            backup,
            sink,
        )
    })?;

    let updated_entry = report
        .updated
        .iter()
        .find(|entry| entry.id == plan.plugin_id.as_str());
    let needs_build = updated_entry.map_or(plan.needs_build, |entry| entry.needs_build);

    Ok(RestoreReport {
        history_id: plan.history_id,
        plugin_id: plan.plugin_id.to_string(),
        old_rev: plan.current_rev,
        new_rev: plan.target_rev,
        resolved_version: plan.target_version,
        declaration_edited,
        needs_build,
        reloaded: report.reloaded,
    })
}

pub fn apply_restore_by_id(
    paths: &RuntimePaths,
    history_id: u64,
    plugin_id: &str,
    no_reload: bool,
) -> Result<RestoreReport, RexipeError> {
    let plan = preview_restore(paths, history_id, plugin_id)?;
    let mut sink = NoopSink;
    apply_restore(paths, &plan, no_reload, &mut sink)
}
