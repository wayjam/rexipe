use super::paths::{
    load_lockfile, load_user_config, resolve_effective_plugin_root, skipped_plugin_ids,
    RuntimePaths,
};
use super::transaction::{
    collect_active_specs, commit_generation_and_reload, Discovery, GenerationBackup,
};
use crate::adapter::AdapterRegistry;
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::{compute_build_cmd_hash, GitRunner};
use crate::model::config::TargetOs;
use crate::model::source::PluginId;
use serde::Serialize;
use std::fs;
use std::process::{Command, Stdio};

#[derive(Debug, Serialize)]
pub struct BuildEntry {
    pub id: String,
    pub cmd: String,
    pub rev: String,
}

#[derive(Debug, Serialize)]
pub struct BuildReport {
    pub built: Vec<BuildEntry>,
    pub skipped: Vec<String>,
    pub reloaded: bool,
}

pub fn cmd_build(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    approve: bool,
    force: bool,
    no_reload: bool,
) -> Result<BuildReport, RexipeError> {
    cmd_build_with_options(paths, target_id, approve, force, no_reload, false)
}

pub fn cmd_build_with_options(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    approve: bool,
    force: bool,
    no_reload: bool,
    stream_output: bool,
) -> Result<BuildReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let cfg = load_user_config(&paths.config_path)?;
    let current_os = TargetOs::current();
    let active_specs = collect_active_specs(paths, &cfg, current_os, Discovery::RequireComplete)?;
    let filter_id = match target_id {
        Some(raw) => {
            let id = PluginId::new(raw)?;
            if !active_specs.contains_key(&id) {
                return Err(RexipeError::Config(format!(
                    "plugin '{id}' is not declared in {}",
                    paths.config_path.display()
                )));
            }
            Some(id)
        }
        None => None,
    };

    let mut lockfile = load_lockfile(&paths.lockfile_path)?.ok_or_else(|| {
        RexipeError::Drift(format!(
            "missing lockfile at {}; run sync first",
            paths.lockfile_path.display()
        ))
    })?;

    let registry = AdapterRegistry::default();
    let config_dir = paths.config_dir();

    let mut built = Vec::new();
    let mut skipped = Vec::new();
    let mut resolved_plugins = Vec::new();

    for (id, (spec, _is_transitive)) in &active_specs {
        if !spec.enabled || !spec.applies_to_os(current_os) {
            continue;
        }
        let plugin_data_dir = paths.plugin_data_dir(id);
        fs::create_dir_all(&plugin_data_dir).map_err(|source| RexipeError::Io {
            path: plugin_data_dir.clone(),
            source,
        })?;

        let (root, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        if !root.is_dir() {
            return Err(RexipeError::Drift(format!(
                "plugin '{id}' checkout missing at {}; run sync first",
                root.display()
            )));
        }

        let mut resolved = registry.resolve(id, spec, &root, &plugin_data_dir, &config_dir)?;
        let is_target = filter_id.as_ref().is_none_or(|t| t == id);

        if is_dev || spec.source.is_local() {
            resolved_plugins.push(resolved);
            continue;
        }

        let Some(cmd_str) = resolved.build_cmd.clone() else {
            if is_target {
                skipped.push(id.to_string());
            }
            resolved_plugins.push(resolved);
            continue;
        };

        let current_hash = compute_build_cmd_hash(Some(&cmd_str));
        let mut entry = lockfile.find(id).cloned().ok_or_else(|| {
            RexipeError::Drift(format!(
                "plugin '{id}' missing from lockfile; run sync first"
            ))
        })?;

        if !is_target || (!force && entry.is_ready(&current_hash)) {
            if is_target {
                skipped.push(id.to_string());
            }
            resolved.ready = entry.is_ready(&current_hash);
            resolved_plugins.push(resolved);
            continue;
        }

        let repo_dir = paths.store_dir().join(id.as_str());
        let head = GitRunner::rev_parse_head(&repo_dir)?;
        if head != entry.rev {
            return Err(RexipeError::Drift(format!(
                "plugin '{id}' checkout ({head}) differs from locked rev ({}); run sync first",
                entry.rev
            )));
        }

        let cmd_changed_or_unbuilt =
            entry.built_rev.is_empty() || entry.build_cmd_hash != current_hash;
        if cmd_changed_or_unbuilt && !approve {
            return Err(RexipeError::Drift(format!(
                "plugin '{id}' requires confirmation before running build command '{cmd_str}'; re-run with --yes"
            )));
        }

        if stream_output {
            eprintln!("[rexipe] building '{id}': {cmd_str}");
            let status = Command::new("sh")
                .args(["-c", &cmd_str])
                .current_dir(&root)
                .env("REXIPE_PLUGIN_ID", id.as_str())
                .env("REXIPE_PLUGIN_DIR", &root)
                .env("REXIPE_DATA_DIR", &plugin_data_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .map_err(|e| {
                    RexipeError::Runtime(format!("failed to run build for '{id}': {e}"))
                })?;
            if !status.success() {
                return Err(RexipeError::Runtime(format!(
                    "build failed for '{id}' (exit code {})",
                    status.code().unwrap_or(1)
                )));
            }
        } else {
            let output = Command::new("sh")
                .args(["-c", &cmd_str])
                .current_dir(&root)
                .env("REXIPE_PLUGIN_ID", id.as_str())
                .env("REXIPE_PLUGIN_DIR", &root)
                .env("REXIPE_DATA_DIR", &plugin_data_dir)
                .output()
                .map_err(|e| {
                    RexipeError::Runtime(format!("failed to run build for '{id}': {e}"))
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let detail = match (stdout.is_empty(), stderr.is_empty()) {
                    (false, false) => format!("{stderr}\n{stdout}"),
                    (true, false) => stderr,
                    (false, true) => stdout,
                    (true, true) => format!("exit code {}", output.status.code().unwrap_or(1)),
                };
                return Err(RexipeError::Runtime(format!(
                    "build failed for '{id}': {detail}"
                )));
            }
        }

        entry.build_cmd_hash = current_hash;
        entry.built_rev = entry.rev.clone();
        let rev = entry.rev.clone();
        lockfile.upsert(entry);

        resolved.ready = true;
        resolved_plugins.push(resolved);
        built.push(BuildEntry {
            id: id.to_string(),
            cmd: cmd_str,
            rev,
        });
    }

    let reloaded = if !built.is_empty() {
        let lock_text = lockfile.to_toml_string().map_err(RexipeError::Runtime)?;
        let skipped_ids = skipped_plugin_ids(&cfg, current_os);
        let mut backup = GenerationBackup::default();
        commit_generation_and_reload(
            &mut backup,
            paths,
            &cfg,
            resolved_plugins,
            &skipped_ids,
            Some(&lock_text),
            no_reload,
        )
        .map_err(|err| backup.rollback(err))?
    } else {
        false
    };

    Ok(BuildReport {
        built,
        skipped,
        reloaded,
    })
}
