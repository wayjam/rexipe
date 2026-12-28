use super::paths::{load_lockfile, load_user_config, resolve_effective_plugin_root, RuntimePaths};
use super::sync::{run_git_tasks_with_sink, short_rev, with_stage};
use super::transaction::{collect_active_specs, Discovery, GenerationBackup};
use super::update::{update, ExactTarget, UpdateReport, UpdateSelection};
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::GitRunner;
use crate::model::config::TargetOs;
use crate::model::lockfile::LockedPlugin;
use crate::model::source::{PluginId, VersionTarget};
use crate::progress::ProgressSink;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize, Deserialize)]
pub struct UpdatePlan {
    /// An empty selection means all plugins, including any newly eligible ones at apply time.
    pub ids: Vec<String>,
    pub entries: Vec<UpdateCandidate>,
    pub skipped: BTreeMap<PluginId, String>,
    pub plan_hash: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateCandidate {
    pub id: PluginId,
    pub source: String,
    pub target: VersionTarget,
    pub old_head: String,
    pub old_lock: LockedPlugin,
    pub new_head: String,
    pub resolved_version: String,
    pub non_fast_forward: bool,
    pub commits: Vec<String>,
    pub stat: String,
}

fn prepare(
    paths: &RuntimePaths,
    ids: Vec<String>,
    sink: &mut dyn ProgressSink,
) -> Result<UpdatePlan, RexipeError> {
    if paths.lockfile_readonly() {
        return Err(RexipeError::Config(format!(
            "read-only lockfile: {}",
            paths.lockfile_path.display()
        )));
    }
    let cfg = load_user_config(&paths.config_path)?;
    let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let os = TargetOs::current();
    let specs = collect_active_specs(paths, &cfg, os, Discovery::BestEffort)?;
    let selected = ids
        .iter()
        .map(|id| PluginId::new(id.as_str()))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let normalized_ids: Vec<String> = selected.iter().map(ToString::to_string).collect();
    if let Some(id) = selected.iter().find(|id| !specs.contains_key(*id)) {
        return Err(RexipeError::Drift(format!(
            "plugin '{id}' no longer declared; refresh and review again"
        )));
    }
    let mut fetch = Vec::new();
    let mut pending = Vec::new();
    let mut skipped = BTreeMap::new();
    for (id, (spec, _)) in &specs {
        if !selected.is_empty() && !selected.contains(id) {
            continue;
        }
        let repo = paths.store_dir().join(id.as_str());
        let reason = if !spec.enabled {
            "disabled"
        } else if !spec.applies_to_os(os) {
            "not available on this OS"
        } else if spec.pin {
            "pinned"
        } else if resolve_effective_plugin_root(paths, &cfg, id, spec)?.1 {
            "dev override"
        } else if spec.source.is_local() {
            "local directory"
        } else if !repo.is_dir() {
            "missing checkout; run sync first"
        } else if let Some(entry) = lock.find(id) {
            if entry.source != spec.source
                || Some(GitRunner::origin(&repo)?) != spec.source.clone_url()
            {
                return Err(RexipeError::Drift(format!(
                    "plugin '{id}' source differs from its lock or origin; check the checkout"
                )));
            }
            fetch.push((id.clone(), String::new(), repo.clone(), true));
            pending.push((id, spec, repo, entry));
            continue;
        } else {
            "missing lock entry; run sync first"
        };
        skipped.insert(id.clone(), reason.to_owned());
    }
    run_git_tasks_with_sink(fetch, sink)?;
    let mut entries = Vec::new();
    for (id, spec, repo, entry) in pending {
        with_stage(sink, id.as_str(), "review", || {
            let old_head = GitRunner::rev_parse_head(&repo)?;
            if old_head != entry.rev {
                return Err(RexipeError::Drift(format!(
                    "plugin '{id}' checkout differs from its lock; run sync first"
                )));
            }
            let target = spec.target();
            let (reference, resolved_version) = GitRunner::resolve_target(&repo, &target)?;
            let new_head = GitRunner::rev_parse(&repo, &reference)?;
            if old_head == new_head
                && entry.resolved_version == resolved_version
                && entry.target.as_ref() == Some(&target)
            {
                skipped.insert(id.clone(), "up to date".into());
                return Ok(((), "up to date".into()));
            }
            let detail = format!("{} -> {}", short_rev(&old_head), short_rev(&new_head));
            entries.push(UpdateCandidate {
                id: id.clone(),
                source: spec.source.canonical_string(),
                target,
                old_head,
                old_lock: entry.clone(),
                new_head,
                resolved_version,
                non_fast_forward: false,
                commits: Vec::new(),
                stat: String::new(),
            });
            Ok(((), detail))
        })?;
    }
    // Bind approval to the exact inputs, independent of localized Git summaries.
    let bytes = serde_json::to_vec(&("rexipe-update-v1", selected, &entries, &skipped))
        .map_err(|err| RexipeError::Runtime(err.to_string()))?;
    let plan_hash = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
    Ok(UpdatePlan {
        ids: normalized_ids,
        entries,
        skipped,
        plan_hash,
    })
}

pub fn preview_update(
    paths: &RuntimePaths,
    ids: Vec<String>,
    sink: &mut dyn ProgressSink,
) -> Result<UpdatePlan, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let mut plan = prepare(paths, ids, sink)?;
    for item in &mut plan.entries {
        let repo = paths.store_dir().join(item.id.as_str());
        (item.non_fast_forward, item.stat) =
            GitRunner::change_summary(&repo, &item.old_head, &item.new_head)?;
        item.commits = GitRunner::commit_summary(&repo, &item.old_head, &item.new_head);
    }
    Ok(plan)
}

pub fn apply_update(
    paths: &RuntimePaths,
    ids: Vec<String>,
    expected: &str,
    no_reload: bool,
    sink: &mut dyn ProgressSink,
) -> Result<UpdateReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let plan = prepare(paths, ids, sink)?;
    if plan.plan_hash != expected {
        return Err(RexipeError::Drift(
            "update plan changed; review again".into(),
        ));
    }
    if plan.entries.is_empty() {
        return Err(RexipeError::Config("No eligible updates".into()));
    }
    let targets = plan
        .entries
        .into_iter()
        .map(|entry| {
            (
                entry.id,
                ExactTarget {
                    rev: entry.new_head,
                    resolved_version: entry.resolved_version,
                },
            )
        })
        .collect();
    GenerationBackup::run(|backup| {
        update(
            paths,
            UpdateSelection::Exact(&targets),
            no_reload,
            backup,
            sink,
        )
    })
}
