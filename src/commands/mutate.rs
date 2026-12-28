use super::history::mark_history_cleanup_failed;
use super::paths::{is_config_readonly, read_optional, RuntimePaths};
use super::sync::{sync_inner, SyncReport};
use super::transaction::{find_plugin_declaration_file, GenerationBackup};
use crate::config_edit::{
    add_plugin_to_toml_with_target, remove_plugin_from_toml, set_plugin_bool_field,
};
use crate::error::{CleanupFailure, PostCommitFailure, RexipeError};
use crate::fs_util::ProcessLock;
use crate::manifest_gen::escape_lua_string;
use crate::model::history::HistoryOperation;
use crate::model::source::{
    home_dir, validate_branch_name, PluginId, PluginSource, VersionSpec, VersionTarget,
};
use crate::service::disable_service;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub fn cmd_add(
    paths: &RuntimePaths,
    source_raw: &str,
    id_override: Option<&str>,
    version_raw: Option<&str>,
    build_raw: Option<&str>,
    no_reload: bool,
) -> Result<SyncReport, RexipeError> {
    cmd_add_with_options(
        paths,
        source_raw,
        id_override,
        version_raw,
        None,
        build_raw,
        no_reload,
    )
}

pub fn cmd_add_with_options(
    paths: &RuntimePaths,
    source_raw: &str,
    id_override: Option<&str>,
    version_raw: Option<&str>,
    branch_raw: Option<&str>,
    build_raw: Option<&str>,
    no_reload: bool,
) -> Result<SyncReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    if is_config_readonly(&paths.config_path) {
        return Err(RexipeError::Config(format!(
            "cannot add plugin: {} is read-only or a symlink",
            paths.config_path.display()
        )));
    }
    let source: PluginSource = source_raw.parse()?;
    let id = match id_override {
        Some(raw) => PluginId::new(raw)?,
        None => source.infer_plugin_id()?,
    };
    let version = match version_raw {
        Some(v) => Some(VersionSpec::parse(v)?),
        None => None,
    };
    if version.is_some() && branch_raw.is_some() {
        return Err(RexipeError::Config(
            "--version and --branch are mutually exclusive".to_string(),
        ));
    }
    let branch = match branch_raw {
        Some(raw) => Some(validate_branch_name(raw)?),
        None => None,
    };
    let target = VersionTarget::from_fields(version.as_ref(), branch.as_deref())?;

    let existing = read_optional(&paths.config_path)?.unwrap_or_else(|| "schema = 1\n".to_string());
    let updated = add_plugin_to_toml_with_target(&existing, &id, &source, &target, build_raw)?;
    GenerationBackup::run(|backup| {
        backup.replace(paths.config_path.clone(), Some(&updated), None)?;
        sync_inner(
            paths,
            false,
            no_reload,
            &[],
            backup,
            HistoryOperation::Add,
            Some(format!("add {id}")),
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InitLuaStatus {
    Created,
    Updated,
    AlreadyConfigured,
    ReadonlySkipped,
}

#[derive(Debug, Serialize)]
pub struct InitReport {
    pub config_path: PathBuf,
    pub config_created: bool,
    pub init_lua_path: PathBuf,
    pub init_lua_status: InitLuaStatus,
    pub loader_path: PathBuf,
    pub snippet: String,
    pub synced: bool,
}

const INIT_MARKER_START: &str = "-- >>> rexipe >>>";
const INIT_MARKER_END: &str = "-- <<< rexipe <<<";

const STARTER_PLUGINS_TOML: &str = "\
schema = 1

[settings]
auto_reload = true
ui_actions = true
strict = false
";

fn format_loader_snippet(loader_path: &Path) -> String {
    let dofile_expr = home_dir()
        .and_then(|home| loader_path.strip_prefix(&home).ok().map(Path::to_path_buf))
        .map(|rel| {
            let normalized = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            format!(
                "os.getenv(\"HOME\") .. {}",
                escape_lua_string(&format!("/{normalized}"))
            )
        })
        .unwrap_or_else(|| escape_lua_string(&loader_path.to_string_lossy()));

    format!("{INIT_MARKER_START}\nlocal pm = dofile({dofile_expr})\npm.load()\n{INIT_MARKER_END}")
}

pub fn cmd_init(paths: &RuntimePaths, no_sync: bool) -> Result<InitReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    GenerationBackup::run(|backup| {
        let config_created = if !paths.config_path.exists() {
            backup.replace(paths.config_path.clone(), Some(STARTER_PLUGINS_TOML), None)?;
            true
        } else {
            false
        };

        let loader_path = paths.loader_path();
        let snippet = format_loader_snippet(&loader_path);
        let init_lua_path = paths.config_dir().join("init.lua");

        let init_lua_status = if is_config_readonly(&init_lua_path) {
            InitLuaStatus::ReadonlySkipped
        } else if init_lua_path.exists() {
            let existing =
                fs::read_to_string(&init_lua_path).map_err(|source| RexipeError::Io {
                    path: init_lua_path.clone(),
                    source,
                })?;
            if existing.contains(INIT_MARKER_START) || existing.contains("rexipe/loader.lua") {
                InitLuaStatus::AlreadyConfigured
            } else {
                let sep = if existing.is_empty() || existing.ends_with("\n\n") {
                    ""
                } else if existing.ends_with('\n') {
                    "\n"
                } else {
                    "\n\n"
                };
                let updated = format!("{existing}{sep}{snippet}\n");
                backup.replace(init_lua_path.clone(), Some(&updated), None)?;
                InitLuaStatus::Updated
            }
        } else {
            backup.replace(init_lua_path.clone(), Some(&format!("{snippet}\n")), None)?;
            InitLuaStatus::Created
        };

        let synced = if no_sync {
            false
        } else {
            sync_inner(
                paths,
                false,
                true,
                &[],
                backup,
                HistoryOperation::Sync,
                Some("init".into()),
            )?;
            true
        };

        Ok(InitReport {
            config_path: paths.config_path.clone(),
            config_created,
            init_lua_path,
            init_lua_status,
            loader_path,
            snippet,
            synced,
        })
    })
}

pub fn cmd_remove(
    paths: &RuntimePaths,
    id_raw: &str,
    no_reload: bool,
) -> Result<SyncReport, RexipeError> {
    cmd_remove_many(paths, &[id_raw], no_reload)
}

pub fn cmd_remove_many<S: AsRef<str>>(
    paths: &RuntimePaths,
    ids_raw: &[S],
    no_reload: bool,
) -> Result<SyncReport, RexipeError> {
    if ids_raw.is_empty() {
        return Err(RexipeError::Config(
            "remove requires at least one plugin id".to_string(),
        ));
    }

    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in ids_raw {
        let id = PluginId::new(raw.as_ref())?;
        if seen.insert(id.clone()) {
            ids.push(id);
        }
    }

    let mut per_file: BTreeMap<PathBuf, Vec<PluginId>> = BTreeMap::new();
    for id in &ids {
        let target_file = find_plugin_declaration_file(&paths.config_path, id)?;
        if is_config_readonly(&target_file) {
            return Err(RexipeError::Config(format!(
                "cannot remove '{id}': {} is read-only or a symlink",
                target_file.display()
            )));
        }
        per_file.entry(target_file).or_default().push(id.clone());
    }

    let remove_detail = format!(
        "remove {}",
        ids.iter().map(PluginId::as_str).collect::<Vec<_>>().join(", ")
    );
    let (report, history_entry_id) = GenerationBackup::run(|backup| {
        for (target_file, file_ids) in per_file {
            let mut content =
                fs::read_to_string(&target_file).map_err(|source| RexipeError::Io {
                    path: target_file.clone(),
                    source,
                })?;
            for id in &file_ids {
                content = remove_plugin_from_toml(&content, id)?;
            }
            backup.replace(target_file, Some(&content), None)?;
        }
        let report = sync_inner(
            paths,
            false,
            no_reload,
            &ids,
            backup,
            HistoryOperation::Remove,
            Some(remove_detail),
        )?;
        Ok((report, backup.history_entry_id()))
    })?;

    let mut cleanup_failures = Vec::new();
    for id in &ids {
        if let Err(err) = disable_service(id) {
            cleanup_failures.push(CleanupFailure {
                id: id.to_string(),
                operation: "disable_service".to_string(),
                message: err.to_string(),
            });
        }
    }

    if !cleanup_failures.is_empty() {
        if let Some(entry_id) = history_entry_id {
            let summary = cleanup_failures
                .iter()
                .map(|f| format!("{} '{}': {}", f.operation, f.id, f.message))
                .collect::<Vec<_>>()
                .join("; ");
            let _ = mark_history_cleanup_failed(paths, entry_id, summary);
        }
        return Err(RexipeError::PostCommit(Box::new(PostCommitFailure {
            operation: "service_cleanup".to_string(),
            failures: cleanup_failures,
        })));
    }

    Ok(report)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginBoolField {
    Enabled,
    Pin,
}

impl PluginBoolField {
    fn key(self) -> &'static str {
        match self {
            PluginBoolField::Enabled => "enabled",
            PluginBoolField::Pin => "pin",
        }
    }
}

pub fn cmd_set_plugin_flag(
    paths: &RuntimePaths,
    id_raw: &str,
    field: PluginBoolField,
    value: bool,
    no_reload: bool,
) -> Result<SyncReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let id = PluginId::new(id_raw)?;
    let target_file = find_plugin_declaration_file(&paths.config_path, &id)?;
    if is_config_readonly(&target_file) {
        return Err(RexipeError::Config(format!(
            "cannot update '{id}': {} is read-only or a symlink",
            target_file.display()
        )));
    }
    let existing = fs::read_to_string(&target_file).map_err(|source| RexipeError::Io {
        path: target_file.clone(),
        source,
    })?;
    let updated = set_plugin_bool_field(&existing, &id, field.key(), value)?;
    let flag_detail = format!("{} {}={}", id, field.key(), value);
    GenerationBackup::run(|backup| {
        backup.replace(target_file, Some(&updated), None)?;
        sync_inner(
            paths,
            false,
            no_reload,
            &[],
            backup,
            HistoryOperation::ToggleFlag,
            Some(flag_detail),
        )
    })
}
