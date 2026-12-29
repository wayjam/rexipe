use crate::config_edit::PluginDeclaration;
use crate::error::RexipeError;
use crate::git::GitRunner;
use crate::model::ir::{validate_plugin_loading, AdapterKind, InitProtocol};
use crate::model::plugin_manifest::NativePluginManifest;
use crate::model::source::{expand_tilde, PluginId, PluginSource, VersionTarget};
use crate::recipe;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

const MANIFEST_FILE: &str = "rexipe.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AddSelection {
    Explicit,
    Builtin,
    Discovered,
    Ambiguous,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AddAlternative {
    pub adapter: AdapterKind,
    pub main: Option<String>,
    pub entry: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AddPlan {
    pub id: String,
    pub source: String,
    pub revision: Option<String>,
    pub adapter: Option<AdapterKind>,
    pub recipe: Option<String>,
    pub main: Option<String>,
    pub entry: Option<String>,
    pub init: Option<InitProtocol>,
    pub selection: AddSelection,
    pub requires_confirmation: bool,
    pub alternatives: Vec<AddAlternative>,
    pub warnings: Vec<String>,
    pub plan_hash: String,
}

#[derive(Debug, Clone, Default)]
pub struct AddOverrides {
    pub adapter: Option<AdapterKind>,
    pub recipe: Option<String>,
    pub main: Option<String>,
    pub entry: Option<String>,
    pub init: Option<InitProtocol>,
}

pub struct ProbeInput<'a> {
    pub id: &'a PluginId,
    pub source: &'a PluginSource,
    pub target: &'a VersionTarget,
    pub build: Option<&'a str>,
    pub overrides: &'a AddOverrides,
    pub config_dir: &'a Path,
    pub data_dir: &'a Path,
    pub existing_config: &'a str,
    pub lockfile_text: Option<&'a str>,
}

struct ProbeCheckout {
    root: PathBuf,
    revision: Option<String>,
    content_hash: Option<String>,
    cleanup_dir: Option<PathBuf>,
}

impl Drop for ProbeCheckout {
    fn drop(&mut self) {
        if let Some(dir) = &self.cleanup_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

pub fn probe_add(input: &ProbeInput<'_>) -> Result<AddPlan, RexipeError> {
    if input.overrides.adapter.is_some() && input.overrides.recipe.is_some() {
        return Err(RexipeError::Config(
            "--adapter and --recipe are mutually exclusive".into(),
        ));
    }
    let checkout = open_checkout(input)?;
    let mut warnings = Vec::new();
    let mut alternatives = Vec::new();
    let (declaration, selection) = select_declaration(input, &checkout.root, &mut alternatives, &mut warnings)?;
    let init = selected_init(input, &checkout.root, &declaration)?;
    let requires_confirmation = declaration
        .as_ref()
        .is_some_and(|decl| decl.recipe.is_some() || decl.adapter != Some(AdapterKind::Native));
    let plan_hash = hash_plan(
        input,
        checkout.revision.as_deref(),
        checkout.content_hash.as_deref(),
        declaration.as_ref(),
        init,
        selection,
    )?;
    Ok(AddPlan {
        id: input.id.to_string(),
        source: input.source.canonical_string(),
        revision: checkout.revision.clone(),
        adapter: declaration.as_ref().and_then(|decl| decl.adapter),
        recipe: declaration.as_ref().and_then(|decl| decl.recipe.clone()),
        main: declaration.as_ref().and_then(|decl| decl.main.clone()),
        entry: declaration.as_ref().and_then(|decl| decl.entry.clone()),
        init,
        selection,
        requires_confirmation,
        alternatives,
        warnings,
        plan_hash,
    })
}

pub fn declaration_from_plan(plan: &AddPlan) -> Result<PluginDeclaration, RexipeError> {
    if plan.adapter.is_none() && plan.recipe.is_none() {
        return Err(RexipeError::Config(format!(
            "plugin '{}' has no unique loading declaration; choose --adapter or --recipe",
            plan.id
        )));
    }
    let declaration = PluginDeclaration {
        adapter: plan.adapter,
        recipe: plan.recipe.clone(),
        main: plan.main.clone(),
        entry: plan.entry.clone(),
        init: plan.init,
    };
    validate_plugin_loading(
        declaration.adapter,
        declaration.recipe.as_deref(),
        declaration.main.as_deref(),
        declaration.entry.as_deref(),
        declaration.init,
    )
    .map_err(RexipeError::Config)?;
    Ok(declaration)
}

fn open_checkout(input: &ProbeInput<'_>) -> Result<ProbeCheckout, RexipeError> {
    if let PluginSource::Path { dir } = input.source {
        let root = expand_tilde(dir);
        if !root.is_dir() {
            return Err(RexipeError::Config(format!(
                "plugin path does not exist: {}",
                root.display()
            )));
        }
        let content_hash = hash_tree(&root)?;
        return Ok(ProbeCheckout {
            root,
            revision: None,
            content_hash: Some(content_hash),
            cleanup_dir: None,
        });
    }

    let store = input.data_dir.join("store").join(input.id.as_str());
    if store.is_dir() {
        GitRunner::validate_checkout(&store)?;
        let (target_ref, _) = GitRunner::resolve_target(&store, input.target)?;
        let revision = GitRunner::rev_parse(&store, &target_ref)?;
        let root = match input.source.subdir() {
            Some(sub) => store.join(sub),
            None => store.clone(),
        };
        if !root.is_dir() {
            return Err(RexipeError::Config(format!(
                "plugin subdir is missing at revision {revision}"
            )));
        }
        return Ok(ProbeCheckout {
            root,
            revision: Some(revision),
            content_hash: None,
            cleanup_dir: None,
        });
    }

    let url = input.source.clone_url().ok_or_else(|| {
        RexipeError::Runtime(format!("missing clone url for {}", input.source.canonical_string()))
    })?;
    let stage_dir = input.data_dir.join("staging").join(format!("probe-{}-{}", input.id, std::process::id()));
    if stage_dir.exists() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    fs::create_dir_all(&stage_dir).map_err(|source| RexipeError::Io {
        path: stage_dir.clone(),
        source,
    })?;
    let repo = stage_dir.join("repo");
    GitRunner::clone(&url, &repo)?;
    let (target_ref, _) = GitRunner::resolve_target(&repo, input.target)?;
    GitRunner::checkout(&repo, &target_ref)?;
    let revision = GitRunner::rev_parse_head(&repo)?;
    let root = match input.source.subdir() {
        Some(sub) => repo.join(sub),
        None => repo,
    };
    if !root.is_dir() {
        return Err(RexipeError::Config(format!(
            "plugin subdir is missing at revision {revision}"
        )));
    }
    Ok(ProbeCheckout {
        root,
        revision: Some(revision),
        content_hash: None,
        cleanup_dir: Some(stage_dir),
    })
}

fn select_declaration(
    input: &ProbeInput<'_>,
    root: &Path,
    alternatives: &mut Vec<AddAlternative>,
    warnings: &mut Vec<String>,
) -> Result<(Option<PluginDeclaration>, AddSelection), RexipeError> {
    if let Some(recipe) = input.overrides.recipe.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        let (manifest, _) = recipe::load(recipe, input.config_dir).map_err(RexipeError::Config)?;
        let declaration = PluginDeclaration {
            adapter: None,
            recipe: Some(recipe.to_string()),
            main: input.overrides.main.clone(),
            entry: None,
            init: input.overrides.init.or(manifest.lua.init),
        };
        validate_plugin_loading(
            declaration.adapter,
            declaration.recipe.as_deref(),
            declaration.main.as_deref(),
            declaration.entry.as_deref(),
            declaration.init,
        )
        .map_err(RexipeError::Config)?;
        return Ok((Some(declaration), AddSelection::Explicit));
    }

    if let Some(adapter) = input.overrides.adapter {
        let declaration = explicit_adapter(input, root, adapter)?;
        return Ok((Some(declaration), AddSelection::Explicit));
    }

    if root.join(MANIFEST_FILE).is_file() {
        let manifest = read_native_manifest(root)?;
        let declaration = PluginDeclaration {
            adapter: Some(AdapterKind::Native),
            recipe: None,
            main: input.overrides.main.clone(),
            entry: None,
            init: input.overrides.init.or(manifest.lua.init),
        };
        return Ok((Some(declaration), AddSelection::Discovered));
    }

    if let Some(reference) = recipe::builtin_for(input.source) {
        let (manifest, _) = recipe::load(reference, input.config_dir).map_err(RexipeError::Config)?;
        let declaration = PluginDeclaration {
            adapter: None,
            recipe: Some(reference.to_string()),
            main: None,
            entry: None,
            init: input.overrides.init.or(manifest.lua.init),
        };
        return Ok((Some(declaration), AddSelection::Builtin));
    }

    let found = discover_alternatives(root, input.id);
    if found.len() == 1 {
        let only = &found[0];
        let declaration = PluginDeclaration {
            adapter: Some(only.adapter),
            recipe: None,
            main: only.main.clone(),
            entry: only.entry.clone(),
            init: input.overrides.init,
        };
        return Ok((Some(declaration), AddSelection::Discovered));
    }
    if found.len() > 1 {
        warnings.push("multiple loading candidates; choose one with --adapter".into());
        alternatives.extend(found);
        return Ok((None, AddSelection::Ambiguous));
    }
    warnings.push("no loading candidate found; pass --adapter or --recipe".into());
    Ok((None, AddSelection::None))
}

fn explicit_adapter(
    input: &ProbeInput<'_>,
    root: &Path,
    adapter: AdapterKind,
) -> Result<PluginDeclaration, RexipeError> {
    let mut declaration = PluginDeclaration {
        adapter: Some(adapter),
        recipe: None,
        main: input.overrides.main.clone(),
        entry: input.overrides.entry.clone(),
        init: input.overrides.init,
    };
    match adapter {
        AdapterKind::Native => {
            if !root.join(MANIFEST_FILE).is_file() {
                return Err(RexipeError::Config(format!(
                    "adapter native requires {MANIFEST_FILE}"
                )));
            }
            let manifest = read_native_manifest(root)?;
            if declaration.init.is_none() {
                declaration.init = manifest.lua.init;
            }
        }
        AdapterKind::LuaModule => {
            let main = declaration
                .main
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| RexipeError::Config("adapter lua-module requires --main".into()))?;
            let base = module_base(root).ok_or_else(|| {
                RexipeError::Config("adapter lua-module requires rex/lua, lua, or rex".into())
            })?;
            if !has_module(&base, main) {
                return Err(RexipeError::Config(format!(
                    "module '{main}' not found under {}",
                    base.display()
                )));
            }
        }
        AdapterKind::RootInit => {
            if !root.join("init.lua").is_file() {
                return Err(RexipeError::Config(
                    "adapter root-init requires root init.lua".into(),
                ));
            }
        }
        AdapterKind::LuaFile => {
            let entry = declaration
                .entry
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| RexipeError::Config("adapter lua-file requires --entry".into()))?;
            if !root.join(entry).is_file() {
                return Err(RexipeError::Config(format!("entry '{entry}' not found")));
            }
        }
        AdapterKind::Script => {}
    }
    validate_plugin_loading(
        declaration.adapter,
        declaration.recipe.as_deref(),
        declaration.main.as_deref(),
        declaration.entry.as_deref(),
        declaration.init,
    )
    .map_err(RexipeError::Config)?;
    Ok(declaration)
}

fn discover_alternatives(root: &Path, id: &PluginId) -> Vec<AddAlternative> {
    let mut found = Vec::new();
    if let Some(base) = module_base(root) {
        let mut mains = Vec::new();
        if has_module(&base, id.as_str()) {
            mains.push(id.as_str().to_string());
        }
        let underscored = id.as_str().replace('-', "_");
        if underscored != id.as_str() && has_module(&base, &underscored) {
            mains.push(underscored);
        }
        for main in mains {
            found.push(AddAlternative {
                adapter: AdapterKind::LuaModule,
                main: Some(main.clone()),
                entry: None,
                reason: format!("Lua module {main}"),
            });
        }
    }
    if root.join("init.lua").is_file() {
        found.push(AddAlternative {
            adapter: AdapterKind::RootInit,
            main: None,
            entry: None,
            reason: "root init.lua".into(),
        });
        found.push(AddAlternative {
            adapter: AdapterKind::LuaFile,
            main: None,
            entry: Some("init.lua".into()),
            reason: "load init.lua as a file".into(),
        });
    }
    if root.join("bin").is_dir() || root.join("install.sh").is_file() || root.join("Makefile").is_file() {
        found.push(AddAlternative {
            adapter: AdapterKind::Script,
            main: None,
            entry: None,
            reason: "build-only layout".into(),
        });
    }
    found
}

fn selected_init(
    input: &ProbeInput<'_>,
    root: &Path,
    declaration: &Option<PluginDeclaration>,
) -> Result<Option<InitProtocol>, RexipeError> {
    let Some(declaration) = declaration else {
        return Ok(input.overrides.init);
    };
    if let Some(init) = declaration.init.or(input.overrides.init) {
        return Ok(Some(init));
    }
    if declaration.recipe.is_some() || declaration.adapter == Some(AdapterKind::Native) {
        if declaration.recipe.is_some() {
            let reference = declaration.recipe.as_deref().unwrap_or("");
            let (manifest, _) = recipe::load(reference, input.config_dir).map_err(RexipeError::Config)?;
            return Ok(manifest.lua.init);
        }
        if root.join(MANIFEST_FILE).is_file() {
            let manifest = read_native_manifest(root)?;
            return Ok(manifest.lua.init);
        }
        return Ok(None);
    }
    Ok(match declaration.adapter {
        Some(AdapterKind::LuaModule) => Some(InitProtocol::SetupOptionsContext),
        Some(AdapterKind::RootInit) => Some(InitProtocol::SetupOptions),
        Some(AdapterKind::LuaFile) | Some(AdapterKind::Script) | Some(AdapterKind::Native) | None => None,
    })
}

fn read_native_manifest(root: &Path) -> Result<NativePluginManifest, RexipeError> {
    let path = root.join(MANIFEST_FILE);
    let raw = fs::read_to_string(&path).map_err(|source| RexipeError::Io {
        path: path.clone(),
        source,
    })?;
    NativePluginManifest::parse_toml(&raw).map_err(|err| {
        RexipeError::Config(format!("invalid {MANIFEST_FILE}: {err}"))
    })
}

fn module_base(root: &Path) -> Option<PathBuf> {
    let rex_lua = root.join("rex").join("lua");
    if rex_lua.is_dir() {
        return Some(rex_lua);
    }
    let plain_lua = root.join("lua");
    if plain_lua.is_dir() {
        return Some(plain_lua);
    }
    let rex_dir = root.join("rex");
    if rex_dir.is_dir() {
        return Some(rex_dir);
    }
    None
}

fn has_module(base: &Path, name: &str) -> bool {
    let rel = name.replace('.', "/");
    base.join(format!("{rel}.lua")).is_file() || base.join(&rel).join("init.lua").is_file()
}

fn hash_plan(
    input: &ProbeInput<'_>,
    revision: Option<&str>,
    content_hash: Option<&str>,
    declaration: Option<&PluginDeclaration>,
    init: Option<InitProtocol>,
    selection: AddSelection,
) -> Result<String, RexipeError> {
    let bytes = serde_json::to_vec(&serde_json::json!([
        "rexipe-add-v1",
        input.id.as_str(),
        input.source.canonical_string(),
        input.target.to_string(),
        input.build.map(str::trim).filter(|value| !value.is_empty()),
        revision,
        content_hash,
        declaration.and_then(|decl| decl.adapter.map(|adapter| adapter.as_str())),
        declaration.and_then(|decl| decl.recipe.as_deref()),
        declaration.and_then(|decl| decl.main.as_deref()),
        declaration.and_then(|decl| decl.entry.as_deref()),
        init.map(|value| value.as_str()),
        selection,
        input.existing_config,
        input.lockfile_text.unwrap_or(""),
        input.overrides.adapter.map(|adapter| adapter.as_str()),
        input.overrides.recipe.as_deref(),
        input.overrides.main.as_deref(),
        input.overrides.entry.as_deref(),
        input.overrides.init.map(|value| value.as_str()),
    ]))
    .map_err(|err| RexipeError::Runtime(err.to_string()))?;
    Ok(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
}

fn hash_tree(root: &Path) -> Result<String, RexipeError> {
    let mut files = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort();
    let mut hasher = Sha256::new();
    for (rel, path) in files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        let bytes = fs::read(&path).map_err(|source| RexipeError::Io { path, source })?;
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

fn collect_files(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) -> Result<(), RexipeError> {
    let entries = fs::read_dir(dir).map_err(|source| RexipeError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| RexipeError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|source| RexipeError::Io {
            path: path.clone(),
            source,
        })?;
        if meta.is_dir() {
            collect_files(root, &path, files)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            files.push((rel, path));
        }
    }
    Ok(())
}
