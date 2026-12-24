use crate::adapter::AdapterRegistry;
use crate::config_edit::{add_plugin_to_toml, remove_plugin_from_toml, set_plugin_bool_field};
use crate::deps::sort_resolved_plugins;
use crate::error::RexipeError;
use crate::fs_util::{write_file_atomic, ProcessLock};
use crate::git::{compute_build_cmd_hash, compute_git_tree_hash, GitRunner};
use crate::manifest_gen::{escape_lua_string, render_generation, ManifestRuntimeMeta};
use crate::model::config::{AdapterPreference, PluginFragment, TargetOs, UserConfig, UserPluginSpec};
use crate::model::ir::ResolvedPlugin;
use crate::model::lockfile::{LockedPlugin, Lockfile};
use crate::model::source::{expand_tilde, home_dir, PluginId, PluginSource, VersionSpec};
use crate::release::ensure_release_asset;
use crate::rex_api::{check_rex_api_constraint, detect_rex_api_revision};
use crate::service::{
    current_unit_path, disable_service, effective_service_command, enable_service,
    is_service_active, run_service_foreground,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

const LOADER_LUA: &str = include_str!("../lua/loader.lua");
const UI_LUA: &str = include_str!("../lua/ui.lua");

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

fn expand_include_pattern(config_dir: &Path, raw: &str) -> Result<Vec<PathBuf>, RexipeError> {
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
    let raw = fs::read_to_string(path).map_err(|source| RexipeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut cfg = UserConfig::parse_toml(&raw).map_err(RexipeError::Config)?;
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

const MAX_PARALLEL_GIT_WORKERS: usize = 4;

fn run_git_tasks_parallel<T, F>(items: Vec<T>, max_workers: usize, f: F) -> Result<(), RexipeError>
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

fn read_optional(path: &Path) -> Result<Option<String>, RexipeError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(RexipeError::Io { path: path.into(), source }),
    }
}

pub fn load_lockfile(path: &Path) -> Result<Option<Lockfile>, RexipeError> {
    read_optional(path)?
        .as_deref()
        .map(Lockfile::parse_toml)
        .transpose()
        .map_err(RexipeError::Drift)
}

fn resolve_plugin_root(paths: &RuntimePaths, id: &PluginId, spec: &UserPluginSpec) -> PathBuf {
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
fn resolve_effective_plugin_root(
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

fn check_plugin_rex_api(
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

fn skipped_plugin_ids(cfg: &UserConfig, current_os: Option<TargetOs>) -> BTreeSet<PluginId> {
    cfg.plugins
        .iter()
        .filter(|(_, spec)| !spec.enabled || !spec.applies_to_os(current_os))
        .map(|(id, _)| id.clone())
        .collect()
}

fn is_config_readonly(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink() || meta.permissions().readonly(),
        Err(_) => false,
    }
}

fn restore_file(path: &Path, text: Option<&str>) -> Result<(), RexipeError> {
    if let Some(text) = text {
        return write_file_atomic(path, text);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(RexipeError::Io { path: path.into(), source }),
    }
}

#[derive(Default)]
struct GenerationBackup {
    files: Vec<(PathBuf, Option<String>)>,
    checkouts: Vec<(PathBuf, String)>,
}

impl GenerationBackup {
    fn checkout(&mut self, repo: &Path, target: &str) -> Result<(), RexipeError> {
        let head = GitRunner::rev_parse_head(repo)?;
        if head != target {
            self.checkouts.push((repo.into(), head));
            GitRunner::checkout(repo, target)?;
        }
        Ok(())
    }

    fn replace(
        &mut self,
        path: PathBuf,
        text: Option<&str>,
        previous: Option<PathBuf>,
    ) -> Result<(), RexipeError> {
        let old = read_optional(&path)?;
        if let Some(previous) = previous {
            self.replace(previous, old.as_deref(), None)?;
        }
        if old.is_some() || text.is_some() {
            restore_file(&path, text)?;
            self.files.push((path, old));
        }
        Ok(())
    }

    fn rollback(self, err: RexipeError) -> RexipeError {
        let mut errors = Vec::new();
        let wrote_files = !self.files.is_empty();
        for (path, old) in self.files.into_iter().rev() {
            if let Err(e) = restore_file(&path, old.as_deref()) {
                errors.push(e.to_string());
            }
        }
        for (repo, head) in self.checkouts.into_iter().rev() {
            if GitRunner::rev_parse_head(&repo).as_ref().ok() != Some(&head) {
                if let Err(e) = GitRunner::checkout(&repo, &head) {
                    errors.push(format!("{}: {e}", repo.display()));
                }
            }
        }
        let outcome = if !errors.is_empty() {
            format!("rollback failed: {}", errors.join("; "))
        } else if wrote_files {
            "rolled back previous generation".to_owned()
        } else {
            return err;
        };
        match err {
            RexipeError::Config(reason) => RexipeError::Config(format!("{reason} ({outcome})")),
            RexipeError::Drift(reason) => RexipeError::Drift(format!("{reason} ({outcome})")),
            other => RexipeError::Drift(format!("{other} ({outcome})")),
        }
    }
}

fn commit_generation_and_reload(
    backup: &mut GenerationBackup,
    paths: &RuntimePaths,
    cfg: &UserConfig,
    resolved_plugins: Vec<ResolvedPlugin>,
    skipped_ids: &BTreeSet<PluginId>,
    new_lock_text: Option<&str>,
    no_reload: bool,
) -> Result<bool, RexipeError> {
    let sorted = sort_resolved_plugins(resolved_plugins, skipped_ids)?;
    let meta = ManifestRuntimeMeta {
        rexipe_bin: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rexipe")),
        rex_bin: find_bin_in_path("rex").filter(|path| path.is_absolute()),
        config_path: paths.config_path.clone(),
        lockfile_path: paths.lockfile_path.clone(),
        data_dir: paths.data_dir.clone(),
        config_readonly: is_config_readonly(&paths.config_path),
        ui_actions: cfg.settings.ui_actions,
        strict: cfg.settings.strict,
    };
    let manifest_lua = render_generation(&sorted, Some(&meta), skipped_ids);
    let previous_lock = paths.previous_lockfile_path();
    if let Some(text) = new_lock_text {
        backup.replace(paths.lockfile_path.clone(), Some(text), Some(previous_lock))?;
    } else {
        let current_lock = read_optional(&paths.lockfile_path)?;
        backup.replace(previous_lock, current_lock.as_deref(), None)?;
    }
    backup.replace(
        paths.manifest_path(),
        Some(&manifest_lua),
        Some(paths.previous_manifest_path()),
    )?;
    backup.replace(paths.loader_path(), Some(LOADER_LUA), None)?;
    backup.replace(paths.ui_path(), Some(UI_LUA), None)?;
    if !no_reload && cfg.settings.auto_reload {
        reload_rex_if_present()
    } else {
        Ok(false)
    }
}

#[derive(Debug, Serialize)]
pub struct RollbackReport {
    pub manifest_restored: bool,
    pub lockfile_restored: bool,
    pub checkouts_restored: Vec<String>,
    pub reloaded: bool,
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
    let auto_reload = !no_reload && load_user_config(&paths.config_path)?.settings.auto_reload;
    let restore_lock = prev_lock.is_some() && read_optional(&paths.lockfile_path)? != prev_lock;
    if restore_lock && is_config_readonly(&paths.lockfile_path) {
        return Err(RexipeError::Config(format!(
            "{} is read-only or a symlink", paths.lockfile_path.display()
        )));
    }
    let mut errors = Vec::new();
    let mut checkouts_restored = Vec::new();
    if let Err(e) = write_file_atomic(&paths.manifest_path(), &prev_manifest) {
        errors.push(e.to_string());
    }
    if let (Some(text), Some(lock)) = (&prev_lock, lock) {
        if restore_lock {
            if let Err(e) = write_file_atomic(&paths.lockfile_path, text) {
                errors.push(e.to_string());
            }
        }
        for entry in lock.plugin {
            let repo = paths.store_dir().join(entry.id.as_str());
            if entry.source.is_local() {
                continue;
            }
            match GitRunner::rev_parse_head(&repo) {
                Ok(head) if head == entry.rev => continue,
                Err(e) => errors.push(format!("{}: {e}", repo.display())),
                Ok(_) => {
                    if let Err(first) = GitRunner::checkout(&repo, &entry.rev) {
                        if let Err(e) = GitRunner::fetch(&repo)
                            .and_then(|_| GitRunner::checkout(&repo, &entry.rev))
                        {
                            errors.push(format!("{}: {first}; {e}", repo.display()));
                            continue;
                        }
                    }
                    checkouts_restored.push(entry.id.to_string());
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(RexipeError::Drift(format!("rollback failed: {}", errors.join("; "))));
    }
    let lockfile_restored = prev_lock.is_some();
    let reloaded = if auto_reload {
        reload_rex_if_present()?
    } else {
        false
    };

    Ok(RollbackReport {
        manifest_restored: true,
        lockfile_restored,
        checkouts_restored,
        reloaded,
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

fn merge_transitive_deps(
    requester_id: &PluginId,
    deps: &BTreeMap<PluginId, crate::model::plugin_manifest::DependencySpec>,
    effective_specs: &mut BTreeMap<PluginId, UserPluginSpec>,
    next_discovered: &mut Vec<(PluginId, UserPluginSpec)>,
    resolved_versions: &BTreeMap<PluginId, String>,
) -> Result<(), RexipeError> {
    for (dep_id, dep_spec) in deps {
        if let Some(existing_spec) = effective_specs.get_mut(dep_id) {
            if existing_spec.source != dep_spec.source {
                return Err(RexipeError::Config(format!(
                    "dependency conflict for '{dep_id}': '{}' vs '{}' (required by '{requester_id}')",
                    existing_spec.source, dep_spec.source
                )));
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

fn check_locked_release_assets(
    id: &PluginId,
    locked: bool,
    entry: &mut LockedPlugin,
    resolved_hashes: &BTreeMap<String, String>,
    lock_dirty: &mut bool,
) -> Result<(), RexipeError> {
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
        adapter: AdapterPreference::Auto,
        enabled: true,
        pin: false,
        dev: None,
        os: None,
        main: None,
        config: None,
        build: None,
        deps: Vec::new(),
        opts: toml::Value::Table(toml::map::Map::new()),
    }
}

#[derive(Clone, Copy)]
enum Discovery {
    BestEffort,
    RequireComplete,
}

fn collect_active_specs(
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
        let result = resolve_effective_plugin_root(paths, cfg, &id, spec).and_then(|(root, _)| {
            if !root.is_dir() {
                return Err(RexipeError::Drift(format!(
                    "plugin '{id}' not installed at {}", root.display()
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

fn find_plugin_declaration_file(config_path: &Path, id: &PluginId) -> Result<PathBuf, RexipeError> {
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

#[derive(Debug, Serialize)]
pub struct SyncPlanItem {
    pub id: String,
    pub action: String,
    pub detail: String,
}

#[derive(Debug, Serialize)]
pub struct SyncReport {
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
    if dry_run {
        return sync_dry_run(paths, locked);
    }
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let mut backup = GenerationBackup::default();
    sync_inner(paths, locked, no_reload, &[], &mut backup).map_err(|err| backup.rollback(err))
}

fn sync_dry_run(paths: &RuntimePaths, locked: bool) -> Result<SyncReport, RexipeError> {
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
            let (effective_root, is_dev) = resolve_effective_plugin_root(paths, &cfg, &id, &spec)?;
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
                planned.push(SyncPlanItem {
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
                });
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
                continue;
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

            if !repo_dir.exists() {
                planned.push(SyncPlanItem {
                    id: id.to_string(),
                    action: "clone".to_string(),
                    detail: match locked_entry {
                        Some(entry) => format!("clone and checkout {}", &entry.rev[..entry.rev.len().min(8)]),
                        None => format!("clone {} and lock", spec.source),
                    },
                });
                if let Some(entry) = locked_entry {
                    resolved_versions.insert(id.clone(), entry.resolved_version.clone());
                }
                processed.insert(id.clone());
                synced.push(id.to_string());
                continue;
            }

            let head = GitRunner::rev_parse_head(&repo_dir)?;
            let mut details = Vec::new();
            let mut action = "up_to_date".to_string();
            let resolved_label = if let Some(entry) = locked_entry {
                if head != entry.rev {
                    action = "checkout".to_string();
                    details.push(format!(
                        "checkout {} -> {}",
                        &head[..head.len().min(8)],
                        &entry.rev[..entry.rev.len().min(8)]
                    ));
                }
                entry.resolved_version.clone()
            } else {
                let (target_ref, label) =
                    GitRunner::resolve_target(&repo_dir, spec.version.as_ref())?;
                action = "lock".to_string();
                details.push(format!("resolve {target_ref} ({label}) and write lock entry"));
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
                let tree_hash = compute_git_tree_hash(&repo_dir, spec.source.subdir())?;
                if locked && entry.tree_hash != tree_hash {
                    return Err(RexipeError::Drift(format!(
                        "tree_hash mismatch for plugin '{id}': expected {}, got {tree_hash}",
                        entry.tree_hash
                    )));
                }
                let mut cloned_entry = entry.clone();
                let mut dummy_dirty = false;
                check_locked_release_assets(
                    &id,
                    locked,
                    &mut cloned_entry,
                    &resolved.release_asset_hashes,
                    &mut dummy_dirty,
                )?;
                let build_hash = compute_build_cmd_hash(resolved.build_cmd.as_deref());
                if entry.needs_build(&build_hash) {
                    if action == "up_to_date" {
                        action = "needs_build".to_string();
                    }
                    details.push("build required before loading".to_string());
                }
            }
            if let Some(asset) = &resolved.release_asset {
                if !asset.dest.is_file() {
                    if action == "up_to_date" {
                        action = "download_asset".to_string();
                    }
                    details.push(format!("download asset {}", asset.dest.display()));
                }
            }

            planned.push(SyncPlanItem {
                id: id.to_string(),
                action,
                detail: if details.is_empty() {
                    format!("at {}", &head[..head.len().min(8)])
                } else {
                    details.join("; ")
                },
            });

            merge_transitive_deps(
                &id,
                &resolved.transitive_deps,
                &mut effective_specs,
                &mut next_discovered,
                &resolved_versions,
            )?;
            processed.insert(id.clone());
            synced.push(id.to_string());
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
    })
}

fn sync_inner(
    paths: &RuntimePaths,
    locked: bool,
    no_reload: bool,
    prune_lock_ids: &[PluginId],
    backup: &mut GenerationBackup,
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

            if !repo_dir.exists() {
                let url = spec.source.clone_url().ok_or_else(|| {
                    RexipeError::Runtime(format!("missing clone url for plugin '{id}'"))
                })?;
                git_tasks.push((id.clone(), url, repo_dir, false));
            } else if let Some(entry) = locked_entry {
                let head = GitRunner::rev_parse_head(&repo_dir)?;
                if head != entry.rev {
                    git_tasks.push((id.clone(), String::new(), repo_dir, true));
                }
            }
        }

        run_git_tasks_parallel(
            git_tasks,
            MAX_PARALLEL_GIT_WORKERS,
            |(_id, url, repo_dir, is_fetch)| {
                if is_fetch {
                    GitRunner::fetch(&repo_dir)?;
                } else {
                    GitRunner::clone(&url, &repo_dir)?;
                }
                Ok(())
            },
        )?;

        let mut next_discovered: Vec<(PluginId, UserPluginSpec)> = Vec::new();
        for (id, spec) in wave {
            let plugin_data_dir = paths.plugin_data_dir(&id);
            fs::create_dir_all(&plugin_data_dir).map_err(|source| RexipeError::Io {
                path: plugin_data_dir.clone(),
                source,
            })?;

            let (effective_root, is_dev) = resolve_effective_plugin_root(paths, &cfg, &id, &spec)?;
            let is_local = is_dev || spec.source.is_local();
            let mut resolved_version_label = String::new();
            let root = if is_local {
                effective_root
            } else {
                let repo_dir = paths.store_dir().join(id.as_str());
                let locked_entry = lockfile.find(&id).cloned();

                if let Some(entry) = &locked_entry {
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
                    backup.checkout(&repo_dir, &entry.rev)?;
                    resolved_version_label = entry.resolved_version.clone();
                } else {
                    let (target_ref, label) =
                        GitRunner::resolve_target(&repo_dir, spec.version.as_ref())?;
                    backup.checkout(&repo_dir, &target_ref)?;
                    resolved_version_label = label;
                }

                effective_root
            };

            let mut resolved =
                registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
            check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
            let build_hash = compute_build_cmd_hash(resolved.build_cmd.as_deref());

            if !is_local {
                let repo_dir = paths.store_dir().join(id.as_str());
                let rev = GitRunner::rev_parse_head(&repo_dir)?;
                let tree_hash = compute_git_tree_hash(&repo_dir, spec.source.subdir())?;

                if let Some(mut entry) = lockfile.find(&id).cloned() {
                    if locked && entry.tree_hash != tree_hash {
                        return Err(RexipeError::Drift(format!(
                            "tree_hash mismatch for plugin '{id}': expected {}, got {tree_hash}",
                            entry.tree_hash
                        )));
                    }
                    let mut entry_dirty = false;
                    check_locked_release_assets(
                        &id,
                        locked,
                        &mut entry,
                        &resolved.release_asset_hashes,
                        &mut entry_dirty,
                    )?;
                    if entry_dirty {
                        lockfile.upsert(entry.clone());
                        lock_dirty = true;
                    }
                    resolved.ready = entry.is_ready(&build_hash);
                } else {
                    let new_entry = LockedPlugin {
                        id: id.clone(),
                        source: spec.source.clone(),
                        subdir: spec.source.subdir().unwrap_or("").to_string(),
                        adapter: resolved.adapter,
                        resolved_version: resolved_version_label.clone(),
                        rev: rev.clone(),
                        tree_hash,
                        build_cmd_hash: build_hash.clone(),
                        built_rev: if build_hash.is_empty() {
                            rev
                        } else {
                            String::new()
                        },
                        release_assets: resolved.release_asset_hashes.clone(),
                    };
                    resolved.ready = new_entry.is_ready(&build_hash);
                    lockfile.upsert(new_entry);
                    lock_dirty = true;
                }
            }

            if let Some(asset) = &resolved.release_asset {
                ensure_release_asset(&id, asset)?;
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

    let skipped_ids = skipped_plugin_ids(&cfg, current_os);
    let reloaded = commit_generation_and_reload(
        backup,
        paths,
        &cfg,
        resolved_plugins,
        &skipped_ids,
        new_lock_text.as_deref(),
        no_reload,
    )?;

    Ok(SyncReport {
        synced,
        skipped,
        manifest_path: paths.manifest_path(),
        reloaded,
        dry_run: false,
        planned: Vec::new(),
    })
}

#[derive(Debug, Serialize)]
pub struct UpdateEntry {
    pub id: String,
    pub old_rev: String,
    pub new_rev: String,
    pub resolved_version: String,
    pub changed: bool,
    pub commits: Vec<String>,
    pub needs_build: bool,
}

#[derive(Debug, Serialize)]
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
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let mut backup = GenerationBackup::default();
    update(paths, target_id, no_reload, &mut backup).map_err(|err| backup.rollback(err))
}

fn update(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    no_reload: bool,
    backup: &mut GenerationBackup,
) -> Result<UpdateReport, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let filter_id = match target_id {
        Some(raw) => {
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
        None => None,
    };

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

        let mut fetch_tasks: Vec<(String, PathBuf, bool)> = Vec::new();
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
            let is_target = filter_id.as_ref().is_none_or(|t| t == id);
            let repo_dir = paths.store_dir().join(id.as_str());
            if !repo_dir.exists() {
                let url = spec.source.clone_url().ok_or_else(|| {
                    RexipeError::Runtime(format!("missing clone url for plugin '{id}'"))
                })?;
                fetch_tasks.push((url, repo_dir, false));
            } else if is_target && !spec.pin {
                fetch_tasks.push((String::new(), repo_dir, true));
            } else if let Some(entry) = lockfile.find(id) {
                let head = GitRunner::rev_parse_head(&repo_dir)?;
                if head != entry.rev {
                    fetch_tasks.push((String::new(), repo_dir, true));
                }
            }
        }
        run_git_tasks_parallel(
            fetch_tasks,
            MAX_PARALLEL_GIT_WORKERS,
            |(url, repo_dir, is_fetch)| {
                if is_fetch {
                    GitRunner::fetch(&repo_dir)?;
                } else {
                    GitRunner::clone(&url, &repo_dir)?;
                }
                Ok(())
            },
        )?;

        let mut next_discovered: Vec<(PluginId, UserPluginSpec)> = Vec::new();
        for (id, spec) in wave {
            let plugin_data_dir = paths.plugin_data_dir(&id);
            fs::create_dir_all(&plugin_data_dir).map_err(|source| RexipeError::Io {
                path: plugin_data_dir.clone(),
                source,
            })?;

            let is_target = filter_id.as_ref().is_none_or(|t| t == &id);
            let (effective_root, is_dev) = resolve_effective_plugin_root(paths, &cfg, &id, &spec)?;
            let is_local = is_dev || spec.source.is_local();

            let (resolved, resolved_ver_label) = if is_local {
                let resolved = registry.resolve(
                    &id,
                    &spec,
                    &effective_root,
                    &plugin_data_dir,
                    &config_dir,
                )?;
                check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                if let Some(asset) = &resolved.release_asset {
                    ensure_release_asset(&id, asset)?;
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
                        backup.checkout(&repo_dir, &entry.rev)?;
                        entry.resolved_version.clone()
                    } else {
                        let (target_ref, label) =
                            GitRunner::resolve_target(&repo_dir, spec.version.as_ref())?;
                        backup.checkout(&repo_dir, &target_ref)?;
                        label
                    };

                    let root = resolve_plugin_root(paths, &id, &spec);
                    let mut resolved =
                        registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
                    check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                    let build_hash = compute_build_cmd_hash(resolved.build_cmd.as_deref());
                    if let Some(entry) = &locked_entry {
                        resolved.ready = entry.is_ready(&build_hash);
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
                            tree_hash,
                            build_cmd_hash: build_hash.clone(),
                            built_rev: if build_hash.is_empty() {
                                rev
                            } else {
                                String::new()
                            },
                            release_assets: resolved.release_asset_hashes.clone(),
                        };
                        resolved.ready = new_entry.is_ready(&build_hash);
                        lockfile.upsert(new_entry);
                    }
                    if let Some(asset) = &resolved.release_asset {
                        ensure_release_asset(&id, asset)?;
                    }
                    (resolved, label)
                } else {
                    let old_entry = lockfile.find(&id).cloned();
                    let old_rev = old_entry
                        .as_ref()
                        .map(|e| e.rev.clone())
                        .unwrap_or_default();

                    let (target_ref, resolved_version) =
                        GitRunner::resolve_target(&repo_dir, spec.version.as_ref())?;
                    backup.checkout(&repo_dir, &target_ref)?;

                    let new_rev = GitRunner::rev_parse_head(&repo_dir)?;
                    let root = resolve_plugin_root(paths, &id, &spec);
                    let mut resolved =
                        registry.resolve(&id, &spec, &root, &plugin_data_dir, &config_dir)?;
                    check_plugin_rex_api(&id, resolved.rex_api.as_deref(), current_api)?;
                    if let Some(asset) = &resolved.release_asset {
                        ensure_release_asset(&id, asset)?;
                    }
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
                        tree_hash,
                        build_cmd_hash: build_hash.clone(),
                        built_rev,
                        release_assets: resolved.release_asset_hashes.clone(),
                    };

                    let needs_build = new_entry.needs_build(&build_hash);
                    resolved.ready = !needs_build;
                    let commits = GitRunner::commit_summary(&repo_dir, &old_rev, &new_rev);
                    let changed = old_rev != new_rev;

                    lockfile.upsert(new_entry);
                    updated.push(UpdateEntry {
                        id: id.to_string(),
                        old_rev,
                        new_rev,
                        resolved_version: resolved_version.clone(),
                        changed,
                        commits,
                        needs_build,
                    });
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
            effective_specs.insert(dep_id, dep_spec);
        }
    }

    let lock_text = lockfile.to_toml_string().map_err(RexipeError::Runtime)?;
    let skipped_ids = skipped_plugin_ids(&cfg, current_os);
    let reloaded = commit_generation_and_reload(
        backup,
        paths,
        &cfg,
        resolved_plugins,
        &skipped_ids,
        Some(&lock_text),
        no_reload,
    )?;

    Ok(UpdateReport {
        updated,
        skipped_pinned,
        reloaded,
    })
}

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

pub fn cmd_add(
    paths: &RuntimePaths,
    source_raw: &str,
    id_override: Option<&str>,
    version_raw: Option<&str>,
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

    let existing = read_optional(&paths.config_path)?.unwrap_or_else(|| "schema = 1\n".to_string());
    let updated = add_plugin_to_toml(&existing, &id, &source, version.as_ref(), build_raw)?;
    let mut backup = GenerationBackup::default();
    backup.replace(paths.config_path.clone(), Some(&updated), None)?;
    sync_inner(paths, false, no_reload, &[], &mut backup).map_err(|err| backup.rollback(err))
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
            format!("os.getenv(\"HOME\") .. {}", escape_lua_string(&format!("/{normalized}")))
        })
        .unwrap_or_else(|| escape_lua_string(&loader_path.to_string_lossy()));

    format!(
        "{INIT_MARKER_START}\nlocal pm = dofile({dofile_expr})\npm.load()\n{INIT_MARKER_END}"
    )
}

pub fn cmd_init(paths: &RuntimePaths, no_sync: bool) -> Result<InitReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let config_created = if !paths.config_path.exists() {
        write_file_atomic(&paths.config_path, STARTER_PLUGINS_TOML)?;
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
        let existing = fs::read_to_string(&init_lua_path).map_err(|source| RexipeError::Io {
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
            write_file_atomic(&init_lua_path, &updated)?;
            InitLuaStatus::Updated
        }
    } else {
        write_file_atomic(&init_lua_path, &format!("{snippet}\n"))?;
        InitLuaStatus::Created
    };

    let synced = if no_sync {
        false
    } else {
        let mut backup = GenerationBackup::default();
        sync_inner(paths, false, true, &[], &mut backup).map_err(|err| backup.rollback(err))?;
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
}

pub fn cmd_remove(
    paths: &RuntimePaths,
    id_raw: &str,
    no_reload: bool,
) -> Result<SyncReport, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let id = PluginId::new(id_raw)?;
    let target_file = find_plugin_declaration_file(&paths.config_path, &id)?;
    if is_config_readonly(&target_file) {
        return Err(RexipeError::Config(format!(
            "cannot remove '{id}': {} is read-only or a symlink",
            target_file.display()
        )));
    }
    let existing = fs::read_to_string(&target_file).map_err(|source| RexipeError::Io {
        path: target_file.clone(),
        source,
    })?;
    let updated = remove_plugin_from_toml(&existing, &id)?;
    let mut backup = GenerationBackup::default();
    backup.replace(target_file, Some(&updated), None)?;
    let report = sync_inner(
        paths,
        false,
        no_reload,
        std::slice::from_ref(&id),
        &mut backup,
    )
    .map_err(|err| backup.rollback(err))?;
    if current_unit_path(&id).is_ok_and(|p| p.is_file()) {
        disable_service(&id)?;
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
    let mut backup = GenerationBackup::default();
    backup.replace(target_file, Some(&updated), None)?;
    sync_inner(paths, false, no_reload, &[], &mut backup).map_err(|err| backup.rollback(err))
}

#[derive(Debug, Serialize)]
pub struct PluginListItem {
    pub id: String,
    pub source: String,
    pub enabled: bool,
    pub pin: bool,
    pub dev: bool,
    pub transitive: bool,
    pub version: Option<String>,
    pub locked_version: Option<String>,
    pub locked_rev: Option<String>,
    pub adapter: Option<String>,
    pub installed: bool,
    pub needs_build: bool,
    pub build_cmd: Option<String>,
    pub has_service: bool,
    pub plugin_dir: PathBuf,
    pub deps: Vec<String>,
}

pub fn cmd_list(paths: &RuntimePaths) -> Result<Vec<PluginListItem>, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let registry = AdapterRegistry::default();
    let config_dir = paths.config_dir();
    let active_specs = collect_active_specs(paths, &cfg, TargetOs::current(), Discovery::BestEffort)?;

    let mut items = Vec::new();
    for (id, (spec, is_transitive)) in &active_specs {
        let (root, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        let installed = root.is_dir();
        let locked = lock.find(id);
        let locked_rev = locked.map(|e| e.rev.clone());
        let locked_version = locked
            .map(|e| e.resolved_version.clone())
            .filter(|v| !v.is_empty());
        let mut adapter = locked.map(|e| e.adapter.as_str().to_string());
        let mut needs_build = false;
        let mut build_cmd = None;
        let mut has_service = false;
        let mut deps: Vec<String> = spec.deps.iter().map(ToString::to_string).collect();

        if installed {
            if let Ok(resolved) = registry.resolve(
                id,
                spec,
                &root,
                &paths.plugin_data_dir(id),
                &config_dir,
            ) {
                adapter = Some(resolved.adapter.as_str().to_string());
                deps = resolved.deps.iter().map(ToString::to_string).collect();
                has_service = !*is_transitive && resolved.service.is_some();
                if !is_dev && !spec.source.is_local() {
                    build_cmd = resolved.build_cmd.clone();
                    let build_hash = compute_build_cmd_hash(resolved.build_cmd.as_deref());
                    needs_build = locked
                        .map_or(!build_hash.is_empty(), |e| e.needs_build(&build_hash));
                }
            }
        }

        items.push(PluginListItem {
            id: id.to_string(),
            source: spec.source.canonical_string(),
            enabled: spec.enabled,
            pin: spec.pin,
            dev: is_dev,
            transitive: *is_transitive,
            version: spec.version.as_ref().map(ToString::to_string),
            locked_version,
            locked_rev,
            adapter,
            installed,
            needs_build,
            build_cmd,
            has_service,
            plugin_dir: root,
            deps,
        });
    }
    Ok(items)
}

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub config_exists: bool,
    pub lockfile_exists: bool,
    pub git_available: bool,
    pub rex_available: bool,
    pub rex_api_revision: Option<u32>,
    pub missing_bins: Vec<String>,
    pub issues: Vec<String>,
}

pub fn cmd_doctor(paths: &RuntimePaths) -> Result<DoctorReport, RexipeError> {
    let mut issues = Vec::new();
    let config_exists = paths.config_path.is_file();
    let lockfile_exists = paths.lockfile_path.is_file();
    let git_available = bin_in_path("git");
    let rex_available = bin_in_path("rex");
    let rex_api_revision = if rex_available {
        detect_rex_api_revision()
    } else {
        None
    };

    if !config_exists {
        issues.push(format!("missing config: {}", paths.config_path.display()));
    }
    if !git_available {
        issues.push("git executable not found in PATH".to_string());
    }
    if !rex_available {
        issues.push("rex executable not found in PATH".to_string());
    }

    let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let mut missing_bins = BTreeSet::new();
    if config_exists {
        match load_user_config(&paths.config_path) {
            Ok(cfg) => {
                let registry = AdapterRegistry::default();
                let config_dir = paths.config_dir();
                let current_os = TargetOs::current();
                let active_specs = collect_active_specs(paths, &cfg, current_os, Discovery::BestEffort)?;
                let mut resolved_all = Vec::new();
                for (id, (spec, _is_transitive)) in &active_specs {
                    if !spec.enabled || !spec.applies_to_os(current_os) {
                        continue;
                    }
                    let (root, is_dev) = match resolve_effective_plugin_root(paths, &cfg, id, spec) {
                        Ok(pair) => pair,
                        Err(err) => {
                            issues.push(err.to_string());
                            continue;
                        }
                    };
                    if !root.is_dir() {
                        issues.push(format!("plugin '{id}' not installed at {}", root.display()));
                        continue;
                    }
                    if let Ok(resolved) =
                        registry.resolve(id, spec, &root, &paths.plugin_data_dir(id), &config_dir)
                    {
                        for bin in &resolved.required_bins {
                            if !bin_in_path(bin) {
                                missing_bins.insert(bin.clone());
                            }
                        }

                        if let Err(err) =
                            check_plugin_rex_api(id, resolved.rex_api.as_deref(), rex_api_revision)
                        {
                            issues.push(err.to_string());
                        }

                        if !is_dev && !spec.source.is_local() {
                            let build_hash =
                                compute_build_cmd_hash(resolved.build_cmd.as_deref());
                            let needs_build = lock
                                .find(id)
                                .map_or(!build_hash.is_empty(), |e| e.needs_build(&build_hash));
                            if needs_build {
                                issues.push(format!(
                                    "plugin '{id}' requires build: run 'rexipe build {id} --yes'"
                                ));
                            }
                        }

                        if let Some(asset) = &resolved.release_asset {
                            if !asset.dest.is_file() {
                                issues.push(format!(
                                    "plugin '{id}' release asset missing at {}; run 'rexipe sync'",
                                    asset.dest.display()
                                ));
                            }
                        }
                        if !is_dev && !spec.source.is_local() {
                            if let Some(entry) = lock.find(id) {
                                if !resolved.release_asset_hashes.is_empty()
                                    && entry.release_assets != resolved.release_asset_hashes
                                {
                                    issues.push(format!(
                                        "plugin '{id}' release_assets lockfile drift; run 'rexipe sync'"
                                    ));
                                }
                            }
                        }

                        let package_json_path = root.join("package.json");
                        if package_json_path.is_file() {
                            if !bin_in_path("node") {
                                missing_bins.insert("node".to_string());
                            }
                            if let Ok(raw) = fs::read_to_string(&package_json_path) {
                                if let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw) {
                                    let has_deps = pkg
                                        .get("dependencies")
                                        .and_then(|d| d.as_object())
                                        .is_some_and(|m| !m.is_empty());
                                    if has_deps
                                        && !root.join("node_modules").is_dir()
                                        && resolved.build_cmd.is_none()
                                    {
                                        issues.push(format!(
                                            "plugin '{id}' has package.json dependencies without node_modules; set build = \"npm ci\" in plugins.toml and run 'rexipe build {id} --yes'"
                                        ));
                                    }
                                }
                            }
                        }

                        resolved_all.push(resolved);
                    }
                }
                let skipped_ids = skipped_plugin_ids(&cfg, current_os);
                if let Err(err) = sort_resolved_plugins(resolved_all, &skipped_ids) {
                    issues.push(err.to_string());
                }
            }
            Err(e) => issues.push(e.to_string()),
        }
    }

    Ok(DoctorReport {
        config_exists,
        lockfile_exists,
        git_available,
        rex_available,
        rex_api_revision,
        missing_bins: missing_bins.into_iter().collect(),
        issues,
    })
}

#[derive(Debug, Serialize)]
pub struct CleanReport {
    pub removed_dirs: Vec<PathBuf>,
    pub pruned_lock_entries: Vec<String>,
    pub dry_run: bool,
}

pub fn cmd_clean(
    paths: &RuntimePaths,
    prune_lock: bool,
    dry_run: bool,
) -> Result<CleanReport, RexipeError> {
    let _lock = if dry_run {
        None
    } else {
        Some(ProcessLock::acquire(&paths.data_dir)?)
    };
    let cfg = load_user_config(&paths.config_path)?;
    let active_specs =
        collect_active_specs(paths, &cfg, TargetOs::current(), Discovery::RequireComplete)?;
    let declared: BTreeSet<&str> = active_specs.keys().map(PluginId::as_str).collect();
    let lock = if prune_lock {
        load_lockfile(&paths.lockfile_path)?
    } else {
        None
    };

    let mut removed_dirs = Vec::new();
    let store = paths.store_dir();
    if store.is_dir() {
        for entry in fs::read_dir(&store).map_err(|source| RexipeError::Io {
            path: store.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| RexipeError::Io {
                path: store.clone(),
                source,
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !declared.contains(name.as_str()) {
                let path = entry.path();
                if !dry_run {
                    fs::remove_dir_all(&path).map_err(|source| RexipeError::Io {
                        path: path.clone(),
                        source,
                    })?;
                }
                removed_dirs.push(path);
            }
        }
    }

    let mut pruned_lock_entries = Vec::new();
    if let Some(mut lock) = lock {
        lock.plugin.retain(|p| {
            let keep = active_specs.contains_key(&p.id);
            if !keep {
                pruned_lock_entries.push(p.id.to_string());
            }
            keep
        });
        if !pruned_lock_entries.is_empty() && !dry_run {
            let text = lock.to_toml_string().map_err(RexipeError::Runtime)?;
            write_file_atomic(&paths.lockfile_path, &text)?;
        }
    }

    Ok(CleanReport {
        removed_dirs,
        pruned_lock_entries,
        dry_run,
    })
}

#[derive(Debug, Serialize)]
pub struct ServiceStatusItem {
    pub id: String,
    pub kind: String,
    pub unit_path: PathBuf,
    pub installed: bool,
    pub active: bool,
    pub command: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ServiceToggleReport {
    pub id: String,
    pub unit_path: PathBuf,
    pub enabled: bool,
    pub removed_existing: bool,
}

fn resolve_plugin_for_service(
    paths: &RuntimePaths,
    id_raw: &str,
) -> Result<(PluginId, ResolvedPlugin), RexipeError> {
    let id = PluginId::new(id_raw)?;
    let cfg = load_user_config(&paths.config_path)?;
    let spec = cfg
        .plugins
        .get(&id)
        .ok_or_else(|| RexipeError::Config(format!("plugin '{id}' not found in plugins.toml")))?;
    if !spec.enabled {
        return Err(RexipeError::Config(format!("plugin '{id}' is disabled")));
    }
    let (root, is_dev) = resolve_effective_plugin_root(paths, &cfg, &id, spec)?;
    if !root.is_dir() {
        return Err(RexipeError::Drift(format!(
            "plugin '{id}' checkout missing at {}; run sync first",
            root.display()
        )));
    }
    let plugin_data_dir = paths.plugin_data_dir(&id);
    fs::create_dir_all(&plugin_data_dir).map_err(|source| RexipeError::Io {
        path: plugin_data_dir.clone(),
        source,
    })?;
    let registry = AdapterRegistry::default();
    let resolved = registry.resolve(&id, spec, &root, &plugin_data_dir, &paths.config_dir())?;
    if !is_dev && !spec.source.is_local() {
        let build_hash = compute_build_cmd_hash(resolved.build_cmd.as_deref());
        if !build_hash.is_empty() {
            let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
            let ready = lock.find(&id).is_some_and(|e| e.is_ready(&build_hash));
            if !ready {
                return Err(RexipeError::Drift(format!(
                    "plugin '{id}' requires build before enabling service: run 'rexipe build {id} --yes'"
                )));
            }
        }
    }
    Ok((id, resolved))
}

pub fn cmd_service_enable(
    paths: &RuntimePaths,
    id_raw: &str,
) -> Result<ServiceToggleReport, RexipeError> {
    let (id, resolved) = resolve_plugin_for_service(paths, id_raw)?;
    let svc = resolved.service.ok_or_else(|| {
        RexipeError::Config(format!(
            "plugin '{id}' does not declare [service] or [events] in rex-plugin.toml"
        ))
    })?;
    let rex_bin = find_bin_in_path("rex");
    let unit_path = enable_service(&id, &svc, &resolved.data_dir, rex_bin.as_deref())?;
    Ok(ServiceToggleReport {
        id: id.to_string(),
        unit_path,
        enabled: true,
        removed_existing: false,
    })
}

pub fn cmd_service_disable(id_raw: &str) -> Result<ServiceToggleReport, RexipeError> {
    let id = PluginId::new(id_raw)?;
    let (unit_path, existed) = disable_service(&id)?;
    Ok(ServiceToggleReport {
        id: id.to_string(),
        unit_path,
        enabled: false,
        removed_existing: existed,
    })
}

pub fn cmd_service_status(
    paths: &RuntimePaths,
    id_filter: Option<&str>,
) -> Result<Vec<ServiceStatusItem>, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let filter_id = id_filter.map(PluginId::new).transpose()?;
    let registry = AdapterRegistry::default();
    let config_dir = paths.config_dir();
    let rex_bin = find_bin_in_path("rex");
    let mut items = Vec::new();

    for (id, spec) in &cfg.plugins {
        if filter_id.as_ref().is_some_and(|f| f != id) {
            continue;
        }
        let Ok((root, _)) = resolve_effective_plugin_root(paths, &cfg, id, spec) else {
            continue;
        };
        if !root.is_dir() {
            continue;
        }
        let Ok(resolved) =
            registry.resolve(id, spec, &root, &paths.plugin_data_dir(id), &config_dir)
        else {
            continue;
        };
        let Some(svc) = resolved.service else {
            continue;
        };
        let unit_path = current_unit_path(id)?;
        let installed = unit_path.is_file();
        let active = is_service_active(id);
        let kind = match svc.kind {
            crate::model::plugin_manifest::ServiceKind::RexScript => "rex-script",
            crate::model::plugin_manifest::ServiceKind::Process => "process",
        }
        .to_string();
        let command = effective_service_command(&svc, rex_bin.as_deref());
        items.push(ServiceStatusItem {
            id: id.to_string(),
            kind,
            unit_path,
            installed,
            active,
            command,
        });
    }

    Ok(items)
}

pub fn cmd_service_run(paths: &RuntimePaths, id_raw: &str) -> Result<i32, RexipeError> {
    let (id, resolved) = resolve_plugin_for_service(paths, id_raw)?;
    let svc = resolved.service.ok_or_else(|| {
        RexipeError::Config(format!(
            "plugin '{id}' does not declare [service] or [events] in rex-plugin.toml"
        ))
    })?;
    let rex_bin = find_bin_in_path("rex");
    run_service_foreground(&id, &svc, &resolved.data_dir, rex_bin.as_deref())
}

#[derive(Debug, Serialize)]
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
    let cfg = load_user_config(&paths.config_path)?;
    let lock = load_lockfile(&paths.lockfile_path)?.unwrap_or_default();
    let current_os = TargetOs::current();
    let active_specs = collect_active_specs(paths, &cfg, current_os, Discovery::BestEffort)?;

    let mut fetch_repos: Vec<PathBuf> = Vec::new();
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
            fetch_repos.push(repo_dir);
        }
    }
    run_git_tasks_parallel(fetch_repos, MAX_PARALLEL_GIT_WORKERS, |repo_dir| {
        GitRunner::fetch(&repo_dir)?;
        Ok(())
    })?;

    let mut results = Vec::new();
    for (id, (spec, is_transitive)) in &active_specs {
        if !spec.enabled || !spec.applies_to_os(current_os) {
            continue;
        }
        let (_, is_dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        if is_dev || spec.source.is_local() {
            results.push(OutdatedEntry {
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
            });
            continue;
        }

        let repo_dir = paths.store_dir().join(id.as_str());
        let locked = lock.find(id);
        let current_version = locked
            .map(|e| e.resolved_version.clone())
            .filter(|v| !v.is_empty());
        let current_rev = locked
            .map(|e| e.rev.clone())
            .or_else(|| repo_dir.is_dir().then(|| GitRunner::rev_parse_head(&repo_dir).ok()).flatten());

        if !repo_dir.is_dir() {
            results.push(OutdatedEntry {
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
            });
            continue;
        }

        let (target_ref, latest_version) =
            GitRunner::resolve_target(&repo_dir, spec.version.as_ref())?;
        let latest_rev = GitRunner::rev_parse(&repo_dir, &target_ref)?;
        let outdated = current_rev.as_deref() != Some(latest_rev.as_str());
        let commits = match current_rev.as_deref() {
            Some(cur) if cur != latest_rev => GitRunner::commit_summary(&repo_dir, cur, &latest_rev),
            _ => Vec::new(),
        };

        results.push(OutdatedEntry {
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
        });
    }

    Ok(results)
}

const CLIENT_MARKER_START: &str = "-- >>> rexipe-client >>>";
const CLIENT_MARKER_END: &str = "-- <<< rexipe-client <<<";

#[derive(Debug, Clone, Serialize)]
pub struct ClientHostEntry {
    pub host_id: String,
    pub host_label: String,
    pub rexipe_bin: String,
    pub local_exec: bool,
}

#[derive(Debug, Serialize)]
pub struct ClientSetupReport {
    pub ui_path: PathBuf,
    pub init_lua_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub init_lua_status: Option<InitLuaStatus>,
    pub hosts: Vec<ClientHostEntry>,
    pub snippet: String,
}

fn default_client_ui_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("rex").join("rexipe-client");
        }
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share")
        .join("rex")
        .join("rexipe-client")
}

fn infer_remote_rexipe_bin(endpoints: &[String]) -> String {
    for ep in endpoints {
        if let Some(rest) = ep.strip_prefix("ssh://") {
            if let Some((user, _)) = rest.split_once('@') {
                if user == "root" {
                    return "/root/.local/bin/rexipe".to_string();
                } else if !user.is_empty() {
                    return format!("/home/{user}/.local/bin/rexipe");
                }
            }
        }
    }
    "rexipe".to_string()
}

fn rex_whoami_host_id(server_label: Option<&str>) -> Result<String, RexipeError> {
    let mut cmd = Command::new("rex");
    if let Some(label) = server_label {
        cmd.args(["-S", label]);
    }
    let out = cmd
        .args(["whoami", "--json"])
        .output()
        .map_err(|e| RexipeError::Runtime(format!("failed to invoke rex whoami: {e}")))?;
    if !out.status.success() {
        return Err(RexipeError::Runtime(format!(
            "rex whoami failed{}: {}",
            server_label.map(|l| format!(" for '{l}'")).unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| {
        RexipeError::Runtime(format!("failed to parse rex whoami JSON: {e}"))
    })?;
    val.get("host_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .ok_or_else(|| RexipeError::Runtime("rex whoami JSON missing 'host_id' field".to_string()))
}

pub fn render_client_snippet(ui_path: &Path, hosts: &[ClientHostEntry]) -> String {
    let dofile_expr = home_dir()
        .and_then(|home| ui_path.strip_prefix(&home).ok().map(Path::to_path_buf))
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
        .unwrap_or_else(|| escape_lua_string(&ui_path.to_string_lossy()));

    let mut out = String::new();
    out.push_str(CLIENT_MARKER_START);
    out.push('\n');
    out.push_str(&format!("local _rexipe_ui_path = {dofile_expr}\n"));
    out.push_str("local _rexipe_ui_file = io.open(_rexipe_ui_path, \"r\")\n");
    out.push_str("if _rexipe_ui_file then\n");
    out.push_str("  _rexipe_ui_file:close()\n");
    out.push_str("  dofile(_rexipe_ui_path).register{\n");
    out.push_str("    hosts = {\n");
    for h in hosts {
        out.push_str(&format!("      [{}] = {{\n", escape_lua_string(&h.host_id)));
        out.push_str(&format!(
            "        host_label = {},\n",
            escape_lua_string(&h.host_label)
        ));
        out.push_str(&format!(
            "        rexipe_bin = {},\n",
            escape_lua_string(&h.rexipe_bin)
        ));
        if h.local_exec {
            out.push_str("        local_exec = true,\n");
        }
        out.push_str("      },\n");
    }
    out.push_str("    },\n");
    out.push_str("  }\n");
    out.push_str("end\n");
    out.push_str(CLIENT_MARKER_END);
    out
}

pub fn cmd_client_setup(
    paths: &RuntimePaths,
    host_filter: &[String],
    rexipe_bin_override: Option<&str>,
    install_dir_override: Option<&Path>,
    include_local: bool,
    write_init: bool,
) -> Result<ClientSetupReport, RexipeError> {
    let ui_dir = install_dir_override
        .map(expand_tilde)
        .unwrap_or_else(default_client_ui_dir);
    let ui_path = ui_dir.join("ui.lua");
    write_file_atomic(&ui_path, UI_LUA)?;

    let mut seen_host_ids = BTreeSet::new();
    let mut hosts = Vec::new();

    if include_local {
        let local_id = rex_whoami_host_id(None)?;
        seen_host_ids.insert(local_id.clone());
        let local_bin = rexipe_bin_override
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "rexipe".to_string())
            });
        hosts.push(ClientHostEntry {
            host_id: local_id,
            host_label: "local".to_string(),
            rexipe_bin: local_bin,
            local_exec: true,
        });
    }

    let filter_set: BTreeSet<&str> = host_filter.iter().map(String::as_str).collect();
    let mut discovered_candidates: Vec<(String, String, Vec<String>)> = Vec::new();
    if bin_in_path("rex") {
        let out = Command::new("rex").args(["hosts", "--json"]).output();
        if let Ok(out) = out {
            if out.status.success() {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                    if let Some(arr) = val.get("hosts").and_then(|v| v.as_array()) {
                        for item in arr {
                            let Some(host_obj) = item.get("host") else {
                                continue;
                            };
                            let Some(label) = host_obj.get("label").and_then(|v| v.as_str()) else {
                                continue;
                            };
                            if !filter_set.is_empty() && !filter_set.contains(label) {
                                continue;
                            }
                            let updated_at = host_obj
                                .get("updated_at")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let endpoints: Vec<String> = host_obj
                                .get("endpoints")
                                .and_then(|v| v.as_array())
                                .map(|eps| {
                                    eps.iter()
                                        .filter_map(|e| e.as_str().map(ToString::to_string))
                                        .collect()
                                })
                                .unwrap_or_default();
                            discovered_candidates.push((updated_at, label.to_string(), endpoints));
                        }
                    }
                }
            }
        }
    }
    // Prefer the most recently updated host label when duplicate labels target the same server.
    discovered_candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    // Also include explicitly requested host labels even if `rex hosts --json` didn't list them.
    for req in host_filter {
        if !discovered_candidates.iter().any(|(_, l, _)| l == req) {
            discovered_candidates.push((String::new(), req.clone(), Vec::new()));
        }
    }

    for (_, label, endpoints) in discovered_candidates {
        let host_id = match rex_whoami_host_id(Some(&label)) {
            Ok(id) => id,
            Err(err) => {
                if !filter_set.is_empty() {
                    return Err(err);
                }
                continue;
            }
        };
        if !seen_host_ids.insert(host_id.clone()) {
            continue;
        }
        let bin = rexipe_bin_override
            .map(ToString::to_string)
            .unwrap_or_else(|| infer_remote_rexipe_bin(&endpoints));
        hosts.push(ClientHostEntry {
            host_id,
            host_label: label,
            rexipe_bin: bin,
            local_exec: false,
        });
    }

    let snippet = render_client_snippet(&ui_path, &hosts);
    let init_lua_path = paths.config_dir().join("init.lua");
    let init_lua_status = if !write_init {
        None
    } else if is_config_readonly(&init_lua_path) {
        Some(InitLuaStatus::ReadonlySkipped)
    } else if let Some(existing) = read_optional(&init_lua_path)? {
        if let (Some(start), Some(end)) = (
            existing.find(CLIENT_MARKER_START),
            existing.find(CLIENT_MARKER_END),
        ) {
            let end_idx = end + CLIENT_MARKER_END.len();
            let updated = format!("{}{snippet}{}", &existing[..start], &existing[end_idx..]);
            write_file_atomic(&init_lua_path, &updated)?;
            Some(InitLuaStatus::Updated)
        } else {
            let sep = if existing.is_empty() || existing.ends_with("\n\n") {
                ""
            } else if existing.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            let updated = format!("{existing}{sep}{snippet}\n");
            write_file_atomic(&init_lua_path, &updated)?;
            Some(InitLuaStatus::Updated)
        }
    } else {
        write_file_atomic(&init_lua_path, &format!("{snippet}\n"))?;
        Some(InitLuaStatus::Created)
    };

    Ok(ClientSetupReport {
        ui_path,
        init_lua_path,
        init_lua_status,
        hosts,
        snippet,
    })
}

fn find_bin_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
}

fn bin_in_path(bin: &str) -> bool {
    find_bin_in_path(bin).is_some()
}

fn reload_rex_if_present() -> Result<bool, RexipeError> {
    if !bin_in_path("rex") {
        return Ok(false);
    }
    let check = Command::new("rex").args(["config", "check"]).output();
    match check {
        Ok(out) if out.status.success() => {
            let reload = Command::new("rex")
                .args(["config", "reload"])
                .output()
                .map_err(|e| RexipeError::Runtime(format!("failed to run rex config reload: {e}")))?;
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
        Err(e) => Err(RexipeError::Runtime(format!("failed to run rex config check: {e}"))),
    }
}
