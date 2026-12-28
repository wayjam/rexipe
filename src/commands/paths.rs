use crate::error::RexipeError;
use crate::model::config::{PluginFragment, TargetOs, UserConfig, UserPluginSpec};
use crate::model::lockfile::Lockfile;
use crate::model::source::{expand_tilde, home_dir, PluginId, PluginSource};
use crate::rex_api::check_rex_api_constraint;
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

pub(super) const MAX_PARALLEL_GIT_WORKERS: usize = 4;

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub config_path: PathBuf,
    pub lockfile_path: PathBuf,
    pub data_dir: PathBuf,
}

impl RuntimePaths {
    pub fn resolve(
        config_override: Option<PathBuf>,
        lockfile_override: Option<PathBuf>,
        data_dir_override: Option<PathBuf>,
        cfg: Option<&UserConfig>,
    ) -> Self {
        let config_path = config_override
            .map(|p| expand_tilde(&p))
            .unwrap_or_else(default_config_path);

        let config_dir = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        let lockfile_path = lockfile_override
            .or_else(|| cfg.and_then(|c| c.settings.lockfile.clone()))
            .map(|p| expand_tilde(&p))
            .unwrap_or_else(|| config_dir.join("plugins.lock"));

        let data_dir = data_dir_override
            .or_else(|| cfg.and_then(|c| c.settings.data_dir.clone()))
            .map(|p| expand_tilde(&p))
            .unwrap_or_else(default_data_dir);

        Self {
            config_path,
            lockfile_path,
            data_dir,
        }
    }

    pub fn config_dir(&self) -> PathBuf {
        self.config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn config_readonly(&self) -> bool {
        is_config_readonly(&self.config_path)
    }

    pub fn lockfile_readonly(&self) -> bool {
        is_config_readonly(&self.lockfile_path)
    }

    pub fn store_dir(&self) -> PathBuf {
        self.data_dir.join("store")
    }

    pub fn plugin_data_dir(&self, id: &PluginId) -> PathBuf {
        self.data_dir.join("data").join(id.as_str())
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.data_dir.join("manifest.lua")
    }

    pub fn loader_path(&self) -> PathBuf {
        self.data_dir.join("loader.lua")
    }

    pub fn ui_path(&self) -> PathBuf {
        self.data_dir.join("ui.lua")
    }

    pub fn previous_dir(&self) -> PathBuf {
        self.data_dir.join("previous")
    }

    pub fn previous_manifest_path(&self) -> PathBuf {
        self.previous_dir().join("manifest.lua")
    }

    pub fn previous_lockfile_path(&self) -> PathBuf {
        self.previous_dir().join("plugins.lock")
    }

    pub fn previous_rollback_path(&self) -> PathBuf {
        self.previous_dir().join("rollback.toml")
    }
}

fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("rex").join("plugins.toml");
        }
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("rex")
        .join("plugins.toml")
}

fn default_data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("rex").join("rexipe");
        }
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share")
        .join("rex")
        .join("rexipe")
}

pub(super) fn expand_include_pattern(
    config_dir: &Path,
    raw: &str,
) -> Result<Vec<PathBuf>, RexipeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let expanded = expand_tilde(Path::new(trimmed));
    if expanded
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(RexipeError::Config(format!(
            "include pattern cannot contain '..': '{trimmed}'"
        )));
    }
    let full = if expanded.is_absolute() {
        expanded
    } else {
        config_dir.join(expanded)
    };

    if full.file_name().and_then(|n| n.to_str()) == Some("*.toml") {
        let dir = full.parent().unwrap_or(config_dir);
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut matches = Vec::new();
        for entry in fs::read_dir(dir).map_err(|source| RexipeError::Io {
            path: dir.to_path_buf(),
            source,
        })? {
            let entry = entry.map_err(|source| RexipeError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
            let p = entry.path();
            if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("toml") {
                matches.push(p);
            }
        }
        matches.sort();
        Ok(matches)
    } else {
        if !full.is_file() {
            return Err(RexipeError::Config(format!(
                "included config file does not exist: {}",
                full.display()
            )));
        }
        Ok(vec![full])
    }
}

pub fn load_user_config(path: &Path) -> Result<UserConfig, RexipeError> {
    load_config_with_origins(path, |_, _| {})
}

pub(super) fn load_config_with_origins(
    path: &Path,
    mut visit: impl FnMut(&Path, &std::collections::BTreeMap<PluginId, UserPluginSpec>),
) -> Result<UserConfig, RexipeError> {
    let raw = fs::read_to_string(path).map_err(|source| RexipeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut cfg = UserConfig::parse_toml(&raw).map_err(RexipeError::Config)?;
    visit(path, &cfg.plugins);
    if cfg.include.is_empty() {
        return Ok(cfg);
    }

    let config_dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let includes = cfg.include.clone();
    for pattern in includes {
        for frag_path in expand_include_pattern(&config_dir, &pattern)? {
            let frag_raw = fs::read_to_string(&frag_path).map_err(|source| RexipeError::Io {
                path: frag_path.clone(),
                source,
            })?;
            let frag = PluginFragment::parse_toml(&frag_raw).map_err(|e| {
                RexipeError::Config(format!("invalid fragment {}: {e}", frag_path.display()))
            })?;
            visit(&frag_path, &frag.plugins);
            for (id, spec) in frag.plugins {
                if cfg.plugins.contains_key(&id) {
                    return Err(RexipeError::Config(format!(
                        "duplicate plugin '{id}' declared in {}",
                        frag_path.display()
                    )));
                }
                cfg.plugins.insert(id, spec);
            }
        }
    }
    Ok(cfg)
}

pub(super) fn run_git_tasks_parallel<T, F>(
    items: Vec<T>,
    max_workers: usize,
    f: F,
) -> Result<(), RexipeError>
where
    T: Send,
    F: Fn(T) -> Result<(), RexipeError> + Sync,
{
    if items.is_empty() {
        return Ok(());
    }
    let worker_count = items.len().min(max_workers.max(1));
    if worker_count == 1 {
        for item in items {
            f(item)?;
        }
        return Ok(());
    }

    let queue = Mutex::new(VecDeque::from(items));
    let first_err: Mutex<Option<RexipeError>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..worker_count {
            let queue = &queue;
            let first_err = &first_err;
            let f = &f;
            s.spawn(move || loop {
                if first_err.lock().ok().is_some_and(|g| g.is_some()) {
                    break;
                }
                let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                let Some(item) = next else {
                    break;
                };
                if let Err(err) = f(item) {
                    if let Ok(mut guard) = first_err.lock() {
                        if guard.is_none() {
                            *guard = Some(err);
                        }
                    }
                    break;
                }
            });
        }
    });

    if let Ok(mut guard) = first_err.lock() {
        if let Some(err) = guard.take() {
            return Err(err);
        }
    }
    Ok(())
}

pub(super) fn read_optional(path: &Path) -> Result<Option<String>, RexipeError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(RexipeError::Io {
            path: path.into(),
            source,
        }),
    }
}

pub fn load_lockfile(path: &Path) -> Result<Option<Lockfile>, RexipeError> {
    read_optional(path)?
        .as_deref()
        .map(Lockfile::parse_toml)
        .transpose()
        .map_err(RexipeError::Drift)
}

pub(super) fn resolve_plugin_root(
    paths: &RuntimePaths,
    id: &PluginId,
    spec: &UserPluginSpec,
) -> PathBuf {
    match &spec.source {
        PluginSource::Path { dir } => expand_tilde(dir),
        PluginSource::GitHub { subdir, .. } | PluginSource::Git { subdir, .. } => {
            let repo_dir = paths.store_dir().join(id.as_str());
            match subdir {
                Some(sub) => repo_dir.join(sub),
                None => repo_dir,
            }
        }
    }
}

/// Resolve the effective plugin root and whether it is a `dev` override.
pub(super) fn resolve_effective_plugin_root(
    paths: &RuntimePaths,
    cfg: &UserConfig,
    id: &PluginId,
    spec: &UserPluginSpec,
) -> Result<(PathBuf, bool), RexipeError> {
    if let Some(dev_path) = spec
        .resolve_dev_path(id, cfg.settings.dev_dir.as_deref())
        .map_err(RexipeError::Config)?
    {
        return Ok((dev_path, true));
    }
    Ok((resolve_plugin_root(paths, id, spec), false))
}

/// Check whether an installed plugin root is usable.
/// For Git-backed non-dev plugins, the checkout at `<store>/<id>` must be a valid Git
/// checkout (and any configured subdir must exist inside it).
pub(super) fn plugin_checkout_installed(
    paths: &RuntimePaths,
    id: &PluginId,
    spec: &UserPluginSpec,
    effective_root: &Path,
    is_dev: bool,
) -> bool {
    if is_dev || spec.source.is_local() {
        return effective_root.is_dir();
    }
    let repo_dir = paths.store_dir().join(id.as_str());
    crate::git::GitRunner::validate_checkout(&repo_dir).is_ok() && effective_root.is_dir()
}

pub(super) fn check_plugin_rex_api(
    id: &PluginId,
    rex_api: Option<&str>,
    current_rev: Option<u32>,
) -> Result<(), RexipeError> {
    let (Some(req), Some(rev)) = (rex_api, current_rev) else {
        return Ok(());
    };
    let ok = check_rex_api_constraint(req, rev).map_err(RexipeError::Config)?;
    if !ok {
        return Err(RexipeError::Drift(format!(
            "plugin '{id}' requires rex_api '{req}', but installed Rex is api revision {rev}"
        )));
    }
    Ok(())
}

pub(super) fn skipped_plugin_ids(
    cfg: &UserConfig,
    current_os: Option<TargetOs>,
) -> BTreeSet<PluginId> {
    cfg.plugins
        .iter()
        .filter(|(_, spec)| !spec.enabled || !spec.applies_to_os(current_os))
        .map(|(id, _)| id.clone())
        .collect()
}

pub(super) fn is_config_readonly(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink() || meta.permissions().readonly(),
        Err(_) => false,
    }
}

pub(super) fn bin_in_path(bin: &str) -> bool {
    if bin == "rex" {
        crate::rex_api::find_rex_binary().is_some()
    } else {
        crate::fs_util::find_bin_in_path(bin).is_some()
    }
}
