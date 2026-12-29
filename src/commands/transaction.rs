use super::history::{record_history_in_backup, GenerationChange};
use super::paths::{
    expand_include_pattern, is_config_readonly, load_user_config, plugin_checkout_installed,
    read_optional, resolve_effective_plugin_root, RuntimePaths,
};
use crate::adapter::AdapterRegistry;
use crate::build_state::{evaluate_build_readiness, manifest_ready_plugin_ids};
use crate::config_edit::TargetDeclarationUndo;
use crate::deps::sort_resolved_plugins;
use crate::error::{RexipeError, RollbackOutcome, RollbackStatus, RolledBackError};
use crate::fs_util::ProcessLock;
use crate::git::GitRunner;
use crate::manifest_gen::{render_generation, ManifestRuntimeMeta};
use crate::model::config::{
    PluginFragment, TargetOs, UserConfig, UserPluginSpec,
};
use crate::model::history::HistoryOperation;
use crate::model::ir::ResolvedPlugin;
use crate::model::lockfile::{LockedPlugin, Lockfile};
use crate::model::source::{PluginId, VersionSpec};
use crate::rex_api::find_rex_binary;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LOADER_LUA: &str = include_str!("../../lua/loader.lua");
const UI_LUA: &str = include_str!("../../lua/ui.lua");
const MANAGER_LUA: &str = include_str!("../../lua/rexipe_manager.lua");

fn restore_file_bytes(path: &Path, bytes: Option<&[u8]>) -> Result<(), RexipeError> {
    if let Some(bytes) = bytes {
        return crate::fs_util::write_bytes_atomic(path, bytes);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(RexipeError::Io {
            path: path.into(),
            source,
        }),
    }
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

pub const PREVIOUS_GENERATION_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviousGenerationMeta {
    pub schema: u32,
    pub target_edits: Vec<TargetDeclarationUndo>,
}

impl PreviousGenerationMeta {
    pub fn new(target_edits: Vec<TargetDeclarationUndo>) -> Self {
        Self {
            schema: PREVIOUS_GENERATION_SCHEMA_VERSION,
            target_edits,
        }
    }

    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        let meta: Self = toml::from_str(raw).map_err(|e| e.to_string())?;
        if meta.schema != PREVIOUS_GENERATION_SCHEMA_VERSION {
            return Err(format!(
                "unsupported rollback metadata schema version {}, expected {}",
                meta.schema, PREVIOUS_GENERATION_SCHEMA_VERSION
            ));
        }
        if meta.target_edits.is_empty() {
            return Err("rollback metadata is missing declaration edits".into());
        }
        Ok(meta)
    }

    pub fn to_toml_string(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| e.to_string())
    }
}

#[derive(Default)]
pub(super) struct GenerationBackup {
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    checkouts: Vec<(PathBuf, String)>,
    target_edits: Vec<TargetDeclarationUndo>,
    history_context: Option<(HistoryOperation, Option<String>)>,
    history_entry_id: Option<u64>,
}

impl GenerationBackup {
    pub(super) fn run<T>(
        operation: impl FnOnce(&mut Self) -> Result<T, RexipeError>,
    ) -> Result<T, RexipeError> {
        let mut backup = Self::default();
        operation(&mut backup).map_err(|err| backup.rollback(err))
    }

    pub(super) fn checkout(&mut self, repo: &Path, target: &str) -> Result<(), RexipeError> {
        let head = GitRunner::rev_parse_head(repo)?;
        if head != target {
            self.checkouts.push((repo.into(), head));
            GitRunner::checkout(repo, target)?;
        }
        Ok(())
    }

    pub(super) fn record_target_edit(&mut self, undo: TargetDeclarationUndo) {
        self.target_edits.push(undo);
    }

    pub(super) fn set_history_context(
        &mut self,
        operation: HistoryOperation,
        detail: Option<String>,
    ) {
        self.history_context = Some((operation, detail));
    }

    pub(super) fn history_entry_id(&self) -> Option<u64> {
        self.history_entry_id
    }

    pub(super) fn replace(
        &mut self,
        path: PathBuf,
        text: Option<&str>,
        previous: Option<PathBuf>,
    ) -> Result<(), RexipeError> {
        self.replace_bytes(path, text.map(str::as_bytes), previous)
    }

    pub(super) fn replace_bytes(
        &mut self,
        path: PathBuf,
        bytes: Option<&[u8]>,
        previous: Option<PathBuf>,
    ) -> Result<(), RexipeError> {
        let old = read_optional_bytes(&path)?;
        let snapshot = previous.is_some();
        if let Some(previous) = previous {
            self.replace_bytes(previous, old.as_deref(), None)?;
        }
        if old.as_deref() != bytes || snapshot {
            restore_file_bytes(&path, bytes)?;
            self.files.push((path, old));
        }
        Ok(())
    }

    fn execute_rollback(self) -> RollbackOutcome {
        let mut errors = Vec::new();
        let mut files_restored = Vec::new();
        let mut checkouts_restored = Vec::new();

        for (path, old) in self.files.into_iter().rev() {
            match restore_file_bytes(&path, old.as_deref()) {
                Ok(()) => files_restored.push(path),
                Err(e) => errors.push(format!("{}: {e}", path.display())),
            }
        }

        for (repo, head) in self.checkouts.into_iter().rev() {
            if GitRunner::rev_parse_head(&repo).as_ref().ok() != Some(&head) {
                match GitRunner::checkout(&repo, &head) {
                    Ok(()) => checkouts_restored.push(repo),
                    Err(e) => errors.push(format!("{}: {e}", repo.display())),
                }
            }
        }

        let status = if !errors.is_empty() {
            RollbackStatus::Incomplete
        } else if !files_restored.is_empty() || !checkouts_restored.is_empty() {
            RollbackStatus::Restored
        } else {
            RollbackStatus::NotNeeded
        };

        RollbackOutcome {
            status,
            files_restored,
            checkouts_restored,
            errors,
        }
    }

    fn rollback(self, err: RexipeError) -> RexipeError {
        let outcome = self.execute_rollback();
        if outcome.status == RollbackStatus::NotNeeded {
            return err;
        }
        RexipeError::RolledBack(Box::new(RolledBackError {
            cause: Box::new(err),
            outcome,
        }))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn commit_generation_and_reload(
    backup: &mut GenerationBackup,
    paths: &RuntimePaths,
    cfg: &UserConfig,
    resolved_plugins: Vec<ResolvedPlugin>,
    skipped_ids: &BTreeSet<PluginId>,
    new_lock_text: Option<&str>,
    no_reload: bool,
    history_op: HistoryOperation,
    history_detail: Option<String>,
) -> Result<bool, RexipeError> {
    let sorted = sort_resolved_plugins(resolved_plugins, skipped_ids)?;
    let mut names = BTreeSet::new();
    let mut flavors = BTreeSet::from(["com.rexipe.manager"]);
    for block in sorted.iter().filter(|p| p.ready).flat_map(|p| &p.blocks) {
        if block.name == "com.rexipe" || !names.insert(&block.name) {
            return Err(RexipeError::Config(format!(
                "reserved or duplicate Rex plugin name '{}'",
                block.name
            )));
        }
        if let Some(flavor) = &block.flavor {
            if !flavors.insert(flavor) {
                return Err(RexipeError::Config(format!(
                    "reserved or duplicate block flavor '{flavor}'"
                )));
            }
        }
    }
    let meta = ManifestRuntimeMeta {
        rexipe_bin: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rexipe")),
        rex_bin: find_rex_binary(),
        config_path: paths.config_path.clone(),
        lockfile_path: paths.lockfile_path.clone(),
        data_dir: paths.data_dir.clone(),
        config_readonly: paths.config_readonly(),
        lockfile_readonly: paths.lockfile_readonly(),
        lua_blocks: crate::rex_api::detect_rex_api_revision().is_some_and(|rev| rev >= 69),
        ui_actions: cfg.settings.ui_actions,
        strict: cfg.settings.strict,
    };
    let old_lock_raw = read_optional(&paths.lockfile_path)?;
    let old_lock = old_lock_raw
        .as_deref()
        .map(Lockfile::parse_toml)
        .transpose()
        .map_err(RexipeError::Drift)?
        .unwrap_or_default();
    let new_lock = match new_lock_text {
        Some(text) => Lockfile::parse_toml(text).map_err(RexipeError::Runtime)?,
        None => old_lock.clone(),
    };
    let previous_lock = paths.previous_lockfile_path();
    let lock = if let Some(text) = new_lock_text {
        if is_config_readonly(&paths.lockfile_path) {
            return Err(RexipeError::Config(format!(
                "{} is read-only or a symlink",
                paths.lockfile_path.display()
            )));
        }
        backup.replace(paths.lockfile_path.clone(), Some(text), Some(previous_lock))?;
        text
    } else {
        backup.replace(previous_lock, old_lock_raw.as_deref(), None)?;
        old_lock_raw.as_deref().unwrap_or_default()
    };
    let manifest_lua = render_generation(&sorted, Some(&meta), skipped_ids, Some((cfg, lock)));
    backup.replace(
        paths.manifest_path(),
        Some(&manifest_lua),
        Some(paths.previous_manifest_path()),
    )?;
    let rollback_meta_text = if backup.target_edits.is_empty() {
        None
    } else {
        Some(
            PreviousGenerationMeta::new(backup.target_edits.clone())
                .to_toml_string()
                .map_err(RexipeError::Runtime)?,
        )
    };
    backup.replace(
        paths.previous_rollback_path(),
        rollback_meta_text.as_deref(),
        None,
    )?;
    backup.replace(paths.loader_path(), Some(LOADER_LUA), None)?;
    backup.replace(paths.ui_path(), Some(UI_LUA), None)?;
    backup.replace(
        paths.data_dir.join("rexipe_manager.lua"),
        Some(MANAGER_LUA),
        None,
    )?;
    let will_reload = !no_reload && cfg.settings.auto_reload && find_rex_binary().is_some();
    let target_edits = backup.target_edits.clone();
    let (effective_op, effective_detail) = backup
        .history_context
        .clone()
        .unwrap_or((history_op, history_detail));
    let ready_plugins = sorted
        .iter()
        .filter(|plugin| plugin.ready)
        .map(|plugin| plugin.id.clone())
        .collect();
    backup.history_entry_id = record_history_in_backup(
        backup,
        paths,
        cfg.settings.history_limit,
        GenerationChange {
            operation: effective_op,
            old_lock: &old_lock,
            new_lock: &new_lock,
            target_edits: &target_edits,
            ready_plugins: &ready_plugins,
            reloaded: will_reload,
            detail: effective_detail,
        },
    )?;
    if !no_reload && cfg.settings.auto_reload {
        reload_rex_if_present()
    } else {
        Ok(false)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RollbackReport {
    pub manifest_restored: bool,
    pub lockfile_restored: bool,
    #[serde(default)]
    pub declarations_restored: Vec<PathBuf>,
    pub checkouts_restored: Vec<String>,
    pub reloaded: bool,
}

fn prepare_declaration_restores(
    config_path: &Path,
    edits: &[TargetDeclarationUndo],
) -> Result<Vec<(PathBuf, String)>, RexipeError> {
    if edits.is_empty() {
        return Ok(Vec::new());
    }
    let mut staged: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut ordered_paths: Vec<PathBuf> = Vec::new();
    for edit in edits.iter().rev() {
        let actual_declaration = match find_plugin_declaration_file(config_path, &edit.id) {
            Ok(path) => path,
            Err(RexipeError::Config(msg)) => {
                return Err(RexipeError::Drift(format!(
                    "cannot restore target for plugin '{}': {msg}",
                    edit.id
                )));
            }
            Err(err) => return Err(err),
        };
        if actual_declaration != edit.declaration {
            return Err(RexipeError::Drift(format!(
                "cannot restore target for plugin '{}': declaration moved from {} to {}",
                edit.id,
                edit.declaration.display(),
                actual_declaration.display()
            )));
        }
        if is_config_readonly(&actual_declaration) {
            return Err(RexipeError::Config(format!(
                "cannot restore target for plugin '{}': {} is read-only or a symlink",
                edit.id,
                actual_declaration.display()
            )));
        }
        let raw = if let Some(existing) = staged.get(&actual_declaration) {
            existing.clone()
        } else {
            ordered_paths.push(actual_declaration.clone());
            fs::read_to_string(&actual_declaration).map_err(|source| RexipeError::Io {
                path: actual_declaration.clone(),
                source,
            })?
        };
        let is_fragment = actual_declaration != config_path;
        let updated = edit.validate_and_render(&raw, &actual_declaration, is_fragment)?;
        staged.insert(actual_declaration, updated);
    }
    let mut writes = Vec::with_capacity(ordered_paths.len());
    for path in ordered_paths {
        if let Some(updated) = staged.remove(&path) {
            writes.push((path, updated));
        }
    }
    Ok(writes)
}

pub fn cmd_rollback(paths: &RuntimePaths, no_reload: bool) -> Result<RollbackReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let prev_manifest_path = paths.previous_manifest_path();
    let prev_manifest = read_optional(&prev_manifest_path)?.ok_or_else(|| {
        RexipeError::Drift(format!(
            "no previous generation available at {}",
            prev_manifest_path.display()
        ))
    })?;
    let prev_lock = read_optional(&paths.previous_lockfile_path())?;
    let lock = prev_lock
        .as_deref()
        .map(Lockfile::parse_toml)
        .transpose()
        .map_err(RexipeError::Drift)?;
    let prev_meta_path = paths.previous_rollback_path();
    let prev_meta = read_optional(&prev_meta_path)?
        .as_deref()
        .map(PreviousGenerationMeta::parse_toml)
        .transpose()
        .map_err(RexipeError::Drift)?;
    let cfg = load_user_config(&paths.config_path)?;
    let auto_reload = !no_reload && cfg.settings.auto_reload;
    let declaration_writes = match &prev_meta {
        Some(meta) => prepare_declaration_restores(&paths.config_path, &meta.target_edits)?,
        None => Vec::new(),
    };
    let current_lock_raw = read_optional(&paths.lockfile_path)?;
    let current_lock = current_lock_raw
        .as_deref()
        .map(Lockfile::parse_toml)
        .transpose()
        .map_err(RexipeError::Drift)?
        .unwrap_or_default();
    let restore_lock = prev_lock.is_some() && current_lock_raw != prev_lock;
    if restore_lock && is_config_readonly(&paths.lockfile_path) {
        return Err(RexipeError::Config(format!(
            "{} is read-only or a symlink",
            paths.lockfile_path.display()
        )));
    }
    let new_lock = if restore_lock {
        lock.clone().unwrap_or_default()
    } else {
        current_lock.clone()
    };
    let mut checkout_targets = Vec::new();
    if let Some(lock) = &lock {
        for entry in &lock.plugin {
            if entry.source.is_local() {
                continue;
            }
            let repo = paths.store_dir().join(entry.id.as_str());
            if GitRunner::rev_parse_head(&repo)? == entry.rev {
                continue;
            }
            checkout_targets.push((entry.id.to_string(), repo, &entry.rev));
        }
    }
    let rollback_target_edits: Vec<TargetDeclarationUndo> = prev_meta
        .as_ref()
        .map(|meta| {
            meta.target_edits
                .iter()
                .map(|undo| TargetDeclarationUndo {
                    id: undo.id.clone(),
                    declaration: undo.declaration.clone(),
                    source: undo.source.clone(),
                    before: undo.expected_after.clone(),
                    expected_after: undo.before.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    GenerationBackup::run(|backup| {
        let mut declarations_restored = Vec::new();
        for (path, updated) in declaration_writes {
            backup.replace(path.clone(), Some(&updated), None)?;
            declarations_restored.push(path);
        }
        let mut checkouts_restored = Vec::new();
        for (id, repo, rev) in checkout_targets {
            if GitRunner::rev_parse(&repo, rev).is_err() {
                GitRunner::fetch(&repo)?;
            }
            backup.checkout(&repo, rev)?;
            checkouts_restored.push(id);
        }
        let ready_ids = manifest_ready_plugin_ids(&prev_manifest);
        if !ready_ids.is_empty() {
            let cfg = load_user_config(&paths.config_path)?;
            let current_os = TargetOs::current();
            let active_specs =
                collect_active_specs(paths, &cfg, current_os, Discovery::BestEffort)?;
            let registry = AdapterRegistry::default();
            let config_dir = paths.config_dir();
            for (id, (spec, _)) in &active_specs {
                if !ready_ids.contains(id) || !spec.enabled || !spec.applies_to_os(current_os) {
                    continue;
                }
                let (root, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
                let is_local = is_dev || spec.source.is_local();
                if is_local || !root.is_dir() {
                    continue;
                }
                let resolved =
                    registry.resolve(id, spec, &root, &paths.plugin_data_dir(id), &config_dir)?;
                let locked_entry = lock.as_ref().and_then(|l| l.find(id));
                if let Some(entry) = locked_entry {
                    entry.check_loading(&resolved)?;
                }
                let head = GitRunner::rev_parse_head(&paths.store_dir().join(id.as_str())).ok();
                let readiness =
                    evaluate_build_readiness(&resolved, locked_entry, head.as_deref(), false)?;
                if readiness.needs_build() {
                    let detail = readiness.reason.unwrap_or_else(|| {
                        "local build receipt does not match restored commit".into()
                    });
                    return Err(RexipeError::Drift(format!(
                        "cannot roll back plugin '{id}' into ready state ({detail}); rollback cannot undo build side effects; run 'rexipe sync' and 'rexipe build {id} --yes'"
                    )));
                }
            }
        }
        if restore_lock {
            backup.replace(paths.lockfile_path.clone(), prev_lock.as_deref(), None)?;
        }
        backup.replace(paths.manifest_path(), Some(&prev_manifest), None)?;
        if prev_meta.is_some() {
            backup.replace(prev_meta_path.clone(), None, None)?;
        }
        let will_reload = auto_reload && find_rex_binary().is_some();
        backup.history_entry_id = record_history_in_backup(
            backup,
            paths,
            cfg.settings.history_limit,
            GenerationChange {
                operation: HistoryOperation::Rollback,
                old_lock: &current_lock,
                new_lock: &new_lock,
                target_edits: &rollback_target_edits,
                ready_plugins: &ready_ids,
                reloaded: will_reload,
                detail: Some("rollback to previous generation".into()),
            },
        )?;
        let reloaded = auto_reload && reload_rex_if_present()?;
        Ok(RollbackReport {
            manifest_restored: true,
            lockfile_restored: restore_lock,
            declarations_restored,
            checkouts_restored,
            reloaded,
        })
    })
}

fn merge_version_constraint(
    dep_id: &PluginId,
    requester_id: &PluginId,
    existing: &mut Option<VersionSpec>,
    incoming: Option<&VersionSpec>,
    already_resolved_version: Option<&str>,
) -> Result<(), RexipeError> {
    let Some(req) = incoming else {
        return Ok(());
    };
    if let Some(resolved_ver) = already_resolved_version {
        if !req
            .matches_resolved_version(resolved_ver)
            .map_err(RexipeError::Config)?
        {
            return Err(RexipeError::Config(format!(
                "dependency version conflict for '{dep_id}': resolved version '{resolved_ver}' does not satisfy '{req}' (required by '{requester_id}')"
            )));
        }
    }
    match existing {
        Some(cur) => {
            let combined = cur.combine(req).map_err(|reason| {
                RexipeError::Config(format!(
                    "dependency version conflict for '{dep_id}': {reason} (required by '{requester_id}')"
                ))
            })?;
            *existing = Some(combined);
        }
        None => {
            *existing = Some(req.clone());
        }
    }
    Ok(())
}

pub(super) fn merge_transitive_deps(
    requester_id: &PluginId,
    deps: &BTreeMap<PluginId, crate::model::plugin_manifest::DependencySpec>,
    effective_specs: &mut BTreeMap<PluginId, UserPluginSpec>,
    next_discovered: &mut Vec<(PluginId, UserPluginSpec)>,
    resolved_versions: &BTreeMap<PluginId, String>,
) -> Result<(), RexipeError> {
    for (dep_id, dep_spec) in deps {
        if let Some(existing) = effective_specs.get(dep_id).or_else(|| {
            next_discovered.iter().find(|(id, _)| id == dep_id).map(|(_, spec)| spec)
        }) {
            if existing.adapter != dep_spec.adapter || existing.recipe != dep_spec.recipe
                || existing.main != dep_spec.main || existing.entry != dep_spec.entry
                || existing.init != dep_spec.init {
                return Err(RexipeError::Config(format!(
                    "dependency conflict for '{dep_id}': incompatible loading declarations (required by '{requester_id}')"
                )));
            }
        }
        if let Some(existing_spec) = effective_specs.get_mut(dep_id) {
            if existing_spec.source != dep_spec.source {
                return Err(RexipeError::Config(format!(
                    "dependency conflict for '{dep_id}': '{}' vs '{}' (required by '{requester_id}')",
                    existing_spec.source, dep_spec.source
                )));
            }
            if existing_spec.branch.is_some() {
                if let Some(req) = &dep_spec.version {
                    let resolved_ver = resolved_versions
                        .get(dep_id)
                        .map(String::as_str)
                        .unwrap_or("");
                    if !req
                        .matches_resolved_version(resolved_ver)
                        .map_err(RexipeError::Config)?
                    {
                        return Err(RexipeError::Config(format!(
                            "dependency version conflict for '{dep_id}': branch target '{}' does not satisfy '{req}' (required by '{requester_id}')",
                            existing_spec.branch.as_deref().unwrap_or("")
                        )));
                    }
                }
                continue;
            }
            let resolved_ver = resolved_versions.get(dep_id).map(String::as_str);
            merge_version_constraint(
                dep_id,
                requester_id,
                &mut existing_spec.version,
                dep_spec.version.as_ref(),
                resolved_ver,
            )?;
            continue;
        }
        if let Some((_, pending_spec)) = next_discovered.iter_mut().find(|(p, _)| p == dep_id) {
            if pending_spec.source != dep_spec.source {
                return Err(RexipeError::Config(format!(
                    "dependency conflict for '{dep_id}': '{}' vs '{}' (required by '{requester_id}')",
                    pending_spec.source, dep_spec.source
                )));
            }
            merge_version_constraint(
                dep_id,
                requester_id,
                &mut pending_spec.version,
                dep_spec.version.as_ref(),
                None,
            )?;
            continue;
        }
        next_discovered.push((dep_id.clone(), transitive_dep_to_user_spec(dep_spec)));
    }
    Ok(())
}

pub(super) fn reconcile_plugin_lock(
    id: &PluginId,
    locked: bool,
    entry: &mut LockedPlugin,
    resolved: &ResolvedPlugin,
    lock_dirty: &mut bool,
) -> Result<(), RexipeError> {
    if let Err(drift) = entry.check_loading(resolved) {
        if locked {
            return Err(drift);
        }
        entry.adapter = resolved.adapter;
        entry.recipe_hash.clone_from(&resolved.recipe_hash);
        *lock_dirty = true;
    }
    let resolved_hashes = &resolved.release_asset_hashes;
    if resolved_hashes.is_empty() {
        if locked && !entry.release_assets.is_empty() {
            return Err(RexipeError::Drift(format!(
                "release asset drift for plugin '{id}': lockfile expects {:?}, manifest declares none",
                entry.release_assets
            )));
        }
        if !entry.release_assets.is_empty() {
            entry.release_assets.clear();
            *lock_dirty = true;
        }
        return Ok(());
    }
    if entry.release_assets != *resolved_hashes {
        if locked {
            return Err(RexipeError::Drift(format!(
                "release asset sha256 drift for plugin '{id}': lockfile {:?} vs manifest {:?}",
                entry.release_assets, resolved_hashes
            )));
        }
        entry.release_assets = resolved_hashes.clone();
        *lock_dirty = true;
    }
    Ok(())
}

fn transitive_dep_to_user_spec(
    dep_spec: &crate::model::plugin_manifest::DependencySpec,
) -> UserPluginSpec {
    UserPluginSpec {
        source: dep_spec.source.clone(),
        version: dep_spec.version.clone(),
        branch: None,
        adapter: dep_spec.adapter,
        recipe: dep_spec.recipe.clone(),
        entry: dep_spec.entry.clone(),
        init: dep_spec.init,
        enabled: true,
        pin: false,
        dev: None,
        os: None,
        main: dep_spec.main.clone(),
        config: None,
        build: None,
        build_outputs: None,
        deps: Vec::new(),
        opts: toml::Value::Table(toml::map::Map::new()),
    }
}

#[derive(Clone, Copy)]
pub(super) enum Discovery {
    BestEffort,
    RequireComplete,
}

pub(super) fn collect_active_specs(
    paths: &RuntimePaths,
    cfg: &UserConfig,
    current_os: Option<TargetOs>,
    discovery: Discovery,
) -> Result<BTreeMap<PluginId, (UserPluginSpec, bool)>, RexipeError> {
    let mut specs: BTreeMap<PluginId, (UserPluginSpec, bool)> = cfg
        .plugins
        .iter()
        .map(|(id, spec)| (id.clone(), (spec.clone(), false)))
        .collect();
    let mut queue: VecDeque<PluginId> = specs.keys().cloned().collect();
    let registry = AdapterRegistry::default();
    let config_dir = paths.config_dir();

    while let Some(id) = queue.pop_front() {
        let (spec, _) = &specs[&id];
        if !spec.enabled || !spec.applies_to_os(current_os) {
            continue;
        }
        let result =
            resolve_effective_plugin_root(paths, cfg, &id, spec).and_then(|(root, is_dev)| {
                if !plugin_checkout_installed(paths, &id, spec, &root, is_dev) {
                    return Err(RexipeError::Drift(format!(
                        "plugin '{id}' not installed at {}",
                        root.display()
                    )));
                }
                Ok(registry.resolve(&id, spec, &root, &paths.plugin_data_dir(&id), &config_dir)?)
            });
        let resolved = match result {
            Ok(plugin) => plugin,
            Err(_) if matches!(discovery, Discovery::BestEffort) => continue,
            Err(err) => return Err(err),
        };
        for (dep_id, dep_spec) in resolved.transitive_deps {
            if !specs.contains_key(&dep_id) {
                specs.insert(
                    dep_id.clone(),
                    (transitive_dep_to_user_spec(&dep_spec), true),
                );
                queue.push_back(dep_id);
            }
        }
    }

    Ok(specs)
}

pub(super) fn find_plugin_declaration_file(
    config_path: &Path,
    id: &PluginId,
) -> Result<PathBuf, RexipeError> {
    let raw = fs::read_to_string(config_path).map_err(|source| RexipeError::Io {
        path: config_path.to_path_buf(),
        source,
    })?;
    let cfg = UserConfig::parse_toml(&raw).map_err(RexipeError::Config)?;
    if cfg.plugins.contains_key(id) {
        return Ok(config_path.to_path_buf());
    }

    let config_dir = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    for pattern in &cfg.include {
        for frag_path in expand_include_pattern(&config_dir, pattern)? {
            let frag_raw = fs::read_to_string(&frag_path).map_err(|source| RexipeError::Io {
                path: frag_path.clone(),
                source,
            })?;
            let frag = PluginFragment::parse_toml(&frag_raw).map_err(|e| {
                RexipeError::Config(format!("invalid fragment {}: {e}", frag_path.display()))
            })?;
            if frag.plugins.contains_key(id) {
                return Ok(frag_path);
            }
        }
    }

    Err(RexipeError::Config(format!(
        "plugin '{id}' not found in {} or included fragments",
        config_path.display()
    )))
}

fn reload_rex_if_present() -> Result<bool, RexipeError> {
    let Some(rex) = find_rex_binary() else {
        return Ok(false);
    };
    let check = Command::new(&rex).args(["config", "check"]).output();
    match check {
        Ok(out) if out.status.success() => {
            let reload = Command::new(&rex)
                .args(["config", "reload"])
                .output()
                .map_err(|e| {
                    RexipeError::Runtime(format!("failed to run rex config reload: {e}"))
                })?;
            if !reload.status.success() {
                return Err(RexipeError::Runtime(format!(
                    "rex config reload failed: {}",
                    String::from_utf8_lossy(&reload.stderr).trim()
                )));
            }
            Ok(true)
        }
        Ok(out) => Err(RexipeError::Drift(format!(
            "rex config check failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
        Err(e) => Err(RexipeError::Runtime(format!(
            "failed to run rex config check: {e}"
        ))),
    }
}
