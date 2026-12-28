use super::paths::{
    is_config_readonly, load_lockfile, load_user_config, resolve_effective_plugin_root,
    RuntimePaths,
};
use super::transaction::{find_plugin_declaration_file, GenerationBackup};
use super::update::{update, ExactTarget, UpdateReport, UpdateSelection};
use crate::config_edit::{set_and_verify_plugin_target, TargetDeclarationUndo};
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::GitRunner;
use crate::model::config::{TargetOs, UserConfig, UserPluginSpec};
use crate::model::history::HistoryOperation;
use crate::model::lockfile::LockedPlugin;
use crate::model::source::{validate_branch_name, PluginId, VersionSpec, VersionTarget};
use crate::progress::ProgressSink;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionPlan {
    pub id: String,
    pub declaration: PathBuf,
    pub source: String,
    pub old_target: String,
    pub new_target: String,
    pub old_head: String,
    pub new_head: String,
    pub resolved_version: String,
    #[serde(default)]
    pub old_lock_rev: Option<String>,
    #[serde(default)]
    pub old_lock_target: Option<String>,
    #[serde(default)]
    pub old_lock_resolved_version: Option<String>,
}

fn declaration_for(paths: &RuntimePaths, plugin: &PluginId) -> Result<PathBuf, RexipeError> {
    let path = find_plugin_declaration_file(&paths.config_path, plugin)?;
    if is_config_readonly(&path) {
        return Err(RexipeError::Config(format!(
            "read-only declaration: {}",
            path.display()
        )));
    }
    if paths.lockfile_readonly() {
        return Err(RexipeError::Config(format!(
            "read-only lockfile: {}",
            paths.lockfile_path.display()
        )));
    }
    Ok(path)
}

fn eligible_spec<'a>(
    paths: &RuntimePaths,
    cfg: &'a UserConfig,
    plugin: &PluginId,
) -> Result<&'a UserPluginSpec, RexipeError> {
    let spec = cfg.plugins.get(plugin).ok_or_else(|| {
        RexipeError::Config(format!(
            "plugin '{plugin}' has no direct declaration; version target requires a declared Git plugin"
        ))
    })?;
    if !spec.enabled {
        return Err(RexipeError::Config(format!(
            "plugin '{plugin}' is disabled"
        )));
    }
    if !spec.applies_to_os(TargetOs::current()) {
        return Err(RexipeError::Config(format!(
            "plugin '{plugin}' does not apply to this OS"
        )));
    }
    if spec.pin {
        return Err(RexipeError::Config(format!(
            "plugin '{plugin}' is pinned; unpin it before changing its target"
        )));
    }
    if spec.source.is_local() {
        return Err(RexipeError::Config(format!(
            "plugin '{plugin}' is a local source; version target requires a Git checkout"
        )));
    }
    let (_, is_dev) = resolve_effective_plugin_root(paths, cfg, plugin, spec)?;
    if is_dev {
        return Err(RexipeError::Config(format!(
            "plugin '{plugin}' uses a dev override; version target requires a Git checkout"
        )));
    }
    Ok(spec)
}

fn requested_target(
    version: Option<&str>,
    branch: Option<&str>,
) -> Result<VersionTarget, RexipeError> {
    if version.is_some() && branch.is_some() {
        return Err(RexipeError::Config(
            "--version and --branch are mutually exclusive".to_string(),
        ));
    }
    if let Some(raw) = version {
        let parsed = VersionSpec::parse(raw).map_err(|err| RexipeError::Config(err.to_string()))?;
        Ok(VersionTarget::Version(parsed))
    } else if let Some(raw) = branch {
        let branch =
            validate_branch_name(raw).map_err(|err| RexipeError::Config(err.to_string()))?;
        Ok(VersionTarget::Branch(branch))
    } else {
        Ok(VersionTarget::Default)
    }
}

fn lock_snapshot(entry: Option<&LockedPlugin>) -> (Option<String>, Option<String>, Option<String>) {
    match entry {
        Some(entry) => (
            Some(entry.rev.clone()),
            entry.target.as_ref().map(ToString::to_string),
            Some(entry.resolved_version.clone()),
        ),
        None => (None, None, None),
    }
}

pub fn preview_version(
    paths: &RuntimePaths,
    id: &str,
    version: Option<&str>,
    branch: Option<&str>,
) -> Result<VersionPlan, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let plugin = PluginId::new(id)?;
    let new_target = requested_target(version, branch)?;
    let cfg = load_user_config(&paths.config_path)?;
    let spec = eligible_spec(paths, &cfg, &plugin)?;
    let declaration = declaration_for(paths, &plugin)?;
    let repo = paths.store_dir().join(plugin.as_str());
    if !repo.is_dir() {
        return Err(RexipeError::Config(format!(
            "plugin '{plugin}' checkout missing at {}; run sync first",
            repo.display()
        )));
    }

    let old_target = spec.target();
    let old_head = GitRunner::rev_parse_head(&repo)?;
    let lock = load_lockfile(&paths.lockfile_path)?;
    let entry = lock.as_ref().and_then(|lock| lock.find(&plugin));
    let (old_lock_rev, old_lock_target, old_lock_resolved_version) = lock_snapshot(entry);

    GitRunner::fetch(&repo)?;
    let (target_ref, resolved_version) = GitRunner::resolve_target(&repo, &new_target)?;
    let new_head = GitRunner::rev_parse(&repo, &target_ref)?;

    Ok(VersionPlan {
        id: plugin.to_string(),
        declaration,
        source: spec.source.canonical_string(),
        old_target: old_target.to_string(),
        new_target: new_target.to_string(),
        old_head,
        new_head,
        resolved_version,
        old_lock_rev,
        old_lock_target,
        old_lock_resolved_version,
    })
}

fn revalidate(
    paths: &RuntimePaths,
    plan: &VersionPlan,
) -> Result<TargetDeclarationUndo, RexipeError> {
    let plugin = PluginId::new(plan.id.as_str())?;
    let new_target: VersionTarget = plan
        .new_target
        .parse()
        .map_err(|err: crate::model::source::SourceError| RexipeError::Config(err.to_string()))?;
    let cfg = load_user_config(&paths.config_path)?;
    let spec = eligible_spec(paths, &cfg, &plugin)?;
    let old_target = spec.target();
    let declaration = find_plugin_declaration_file(&paths.config_path, &plugin)?;
    if declaration != plan.declaration {
        return Err(RexipeError::Drift(
            "version declaration changed; review again".to_string(),
        ));
    }
    if is_config_readonly(&declaration) || paths.lockfile_readonly() {
        return Err(RexipeError::Config(format!(
            "read-only declaration or lockfile for plugin '{plugin}'"
        )));
    }
    if spec.source.canonical_string() != plan.source {
        return Err(RexipeError::Drift(
            "plugin source changed; review again".to_string(),
        ));
    }
    if spec.target().to_string() != plan.old_target {
        return Err(RexipeError::Drift(
            "plugin target changed; review again".to_string(),
        ));
    }

    let repo = paths.store_dir().join(plugin.as_str());
    if !repo.is_dir() {
        return Err(RexipeError::Drift(format!(
            "plugin '{plugin}' checkout missing; review again"
        )));
    }
    if GitRunner::rev_parse_head(&repo)? != plan.old_head {
        return Err(RexipeError::Drift(
            "plugin checkout changed; review again".to_string(),
        ));
    }
    let lock = load_lockfile(&paths.lockfile_path)?;
    let entry = lock.as_ref().and_then(|lock| lock.find(&plugin));
    let (lock_rev, lock_target, lock_resolved) = lock_snapshot(entry);
    if lock_rev != plan.old_lock_rev
        || lock_target != plan.old_lock_target
        || lock_resolved != plan.old_lock_resolved_version
    {
        return Err(RexipeError::Drift(
            "lockfile changed; review again".to_string(),
        ));
    }
    if let Some(entry) = entry {
        if entry.source.canonical_string() != plan.source {
            return Err(RexipeError::Drift(
                "lockfile source changed; review again".to_string(),
            ));
        }
    }

    GitRunner::fetch(&repo)?;
    let (target_ref, resolved_version) = GitRunner::resolve_target(&repo, &new_target)?;
    let new_head = GitRunner::rev_parse(&repo, &target_ref)?;
    if new_head != plan.new_head || resolved_version != plan.resolved_version {
        return Err(RexipeError::Drift(
            "version preview changed; review again".to_string(),
        ));
    }
    if GitRunner::rev_parse_head(&repo)? != plan.old_head {
        return Err(RexipeError::Drift(
            "plugin checkout changed; review again".to_string(),
        ));
    }
    Ok(TargetDeclarationUndo {
        id: plugin,
        declaration,
        source: spec.source.clone(),
        before: old_target,
        expected_after: new_target,
    })
}

pub fn apply_version(
    paths: &RuntimePaths,
    plan: &VersionPlan,
    no_reload: bool,
    sink: &mut dyn ProgressSink,
) -> Result<UpdateReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let undo = revalidate(paths, plan)?;
    let raw = fs::read_to_string(&undo.declaration).map_err(|source| RexipeError::Io {
        path: undo.declaration.clone(),
        source,
    })?;
    let is_fragment = undo.declaration != paths.config_path;
    let updated = set_and_verify_plugin_target(&raw, &undo.id, &undo.expected_after, is_fragment)?;

    let mut targets = BTreeMap::new();
    targets.insert(
        undo.id.clone(),
        ExactTarget {
            rev: plan.new_head.clone(),
            resolved_version: plan.resolved_version.clone(),
        },
    );
    let detail = format!("{} target {} -> {}", plan.id, plan.old_target, plan.new_target);
    GenerationBackup::run(|backup| {
        backup.replace(undo.declaration.clone(), Some(&updated), None)?;
        if undo.before != undo.expected_after {
            backup.record_target_edit(undo);
        }
        backup.set_history_context(HistoryOperation::VersionTarget, Some(detail));
        update(paths, UpdateSelection::Exact(&targets), no_reload, backup, sink)
    })
}
