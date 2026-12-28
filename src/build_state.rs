use crate::error::RexipeError;
use crate::git::compute_build_steps_hash;
use crate::model::ir::ResolvedPlugin;
use crate::model::lockfile::LockedPlugin;
use crate::model::plugin_manifest::{BuildOutputKind, BuildOutputSpec};
use crate::model::source::PluginId;
use crate::release::current_platform_key;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const BUILD_RECEIPT_SCHEMA_VERSION: u32 = 1;

fn default_receipt_schema() -> u32 {
    BUILD_RECEIPT_SCHEMA_VERSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
    #[default]
    NotRequired,
    PendingBuild,
    BuiltUnverified,
    ArtifactsVerified,
}

impl BuildStatus {
    pub fn needs_build(self) -> bool {
        matches!(self, Self::PendingBuild)
    }

    pub fn is_ready(self) -> bool {
        !self.needs_build()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedBuildOutput {
    pub spec: String,
    pub path: PathBuf,
    pub kind: BuildOutputKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildReadiness {
    pub status: BuildStatus,
    pub missing_outputs: Vec<String>,
    pub reason: Option<String>,
}

impl BuildReadiness {
    pub fn needs_build(&self) -> bool {
        self.status.needs_build()
    }

    pub fn is_ready(&self) -> bool {
        self.status.is_ready()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalBuildReceipt {
    #[serde(default = "default_receipt_schema")]
    pub schema: u32,
    pub id: PluginId,
    pub rev: String,
    pub build_cmd_hash: String,
    pub platform: String,
    #[serde(default)]
    pub outputs_hash: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_outputs: Vec<String>,
}

impl LocalBuildReceipt {
    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        let receipt: Self = toml::from_str(raw).map_err(|e| e.to_string())?;
        if receipt.schema != BUILD_RECEIPT_SCHEMA_VERSION {
            return Err(format!(
                "unsupported build receipt schema version {}, expected {}",
                receipt.schema, BUILD_RECEIPT_SCHEMA_VERSION
            ));
        }
        Ok(receipt)
    }

    pub fn to_toml_string(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputRoot {
    Bin,
    Data,
    Plugin,
}

fn parse_build_output_spec(
    item: &BuildOutputSpec,
    field: &str,
    idx: usize,
) -> Result<(OutputRoot, &'static str, String), String> {
    let raw = item.path.trim();
    if raw.is_empty() {
        return Err(format!("{field}[{idx}] cannot be empty"));
    }
    if raw.contains('\0') {
        return Err(format!("{field}[{idx}] cannot contain NUL bytes"));
    }
    if raw.contains('\\') {
        return Err(format!(
            "{field}[{idx}] must use '/' path separators: '{raw}'"
        ));
    }
    if raw.ends_with('/') && item.kind == BuildOutputKind::File {
        return Err(format!(
            "{field}[{idx}] ends with '/' so it must use kind = \"dir\": '{raw}'"
        ));
    }

    let (root_kind, canonical_prefix, rel_str) = if let Some(rest) = raw.strip_prefix("$BIN_DIR/") {
        (OutputRoot::Bin, "$BIN_DIR/", rest)
    } else if let Some(rest) = raw.strip_prefix("$DATA_DIR/") {
        (OutputRoot::Data, "$DATA_DIR/", rest)
    } else if let Some(rest) = raw.strip_prefix("$PLUGIN_DIR/") {
        (OutputRoot::Plugin, "", rest)
    } else if raw.starts_with('$') {
        return Err(format!(
            "{field}[{idx}] uses unsupported variable prefix in '{raw}'; allowed prefixes are $DATA_DIR/, $BIN_DIR/, $PLUGIN_DIR/, or a checkout-relative path"
        ));
    } else {
        (OutputRoot::Plugin, "", raw)
    };

    let rel = Path::new(rel_str);
    if rel_str.is_empty() || rel.is_absolute() {
        return Err(format!(
            "{field}[{idx}] must be a relative path within plugin data or checkout: '{raw}'"
        ));
    }

    let mut normalized_parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => normalized_parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "{field}[{idx}] cannot escape plugin data or checkout root: '{raw}'"
                ));
            }
        }
    }
    if normalized_parts.is_empty() {
        return Err(format!(
            "{field}[{idx}] must name a file or directory inside plugin data or checkout: '{raw}'"
        ));
    }

    Ok((root_kind, canonical_prefix, normalized_parts.join("/")))
}

fn format_canonical_spec(prefix: &str, normalized_rel: &str, kind: BuildOutputKind) -> String {
    match kind {
        BuildOutputKind::File => format!("{prefix}{normalized_rel}"),
        BuildOutputKind::Dir => format!("{prefix}{normalized_rel}/"),
    }
}

pub fn validate_build_output_specs(specs: &[BuildOutputSpec], field: &str) -> Result<(), String> {
    let mut seen = BTreeMap::new();
    for (idx, item) in specs.iter().enumerate() {
        let (_, prefix, normalized_rel) = parse_build_output_spec(item, field, idx)?;
        let key = format!("{prefix}{normalized_rel}");
        if let Some(prev_kind) = seen.insert(key.clone(), item.kind) {
            if prev_kind != item.kind {
                return Err(format!(
                    "{field}[{idx}] duplicates '{key}' with conflicting kind"
                ));
            }
        }
    }
    Ok(())
}

pub fn resolve_build_outputs(
    root: &Path,
    data_dir: &Path,
    specs: &[BuildOutputSpec],
    field: &str,
) -> Result<Vec<ResolvedBuildOutput>, String> {
    let mut resolved = Vec::with_capacity(specs.len());
    let mut seen = BTreeMap::new();
    for (idx, item) in specs.iter().enumerate() {
        let (root_kind, canonical_prefix, normalized_rel) =
            parse_build_output_spec(item, field, idx)?;
        let base = match root_kind {
            OutputRoot::Bin => data_dir.join("bin"),
            OutputRoot::Data => data_dir.to_path_buf(),
            OutputRoot::Plugin => root.to_path_buf(),
        };
        let key = format!("{canonical_prefix}{normalized_rel}");
        if let Some(prev_kind) = seen.insert(key.clone(), item.kind) {
            if prev_kind != item.kind {
                return Err(format!(
                    "{field}[{idx}] duplicates '{key}' with conflicting kind"
                ));
            }
            continue;
        }
        let canonical_spec = format_canonical_spec(canonical_prefix, &normalized_rel, item.kind);
        resolved.push(ResolvedBuildOutput {
            spec: canonical_spec,
            path: base.join(&normalized_rel),
            kind: item.kind,
        });
    }
    Ok(resolved)
}

pub fn format_build_cmd_display<S: AsRef<str>>(steps: &[S]) -> Option<String> {
    let trimmed: Vec<&str> = steps
        .iter()
        .map(|s| s.as_ref().trim())
        .filter(|s| !s.is_empty())
        .collect();
    match trimmed.as_slice() {
        [] => None,
        [single] => Some((*single).to_string()),
        many => {
            let total = many.len();
            Some(
                many.iter()
                    .enumerate()
                    .map(|(idx, step)| format!("[{}/{}] {}", idx + 1, total, step))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
    }
}

pub fn compute_build_outputs_hash(outputs: &[ResolvedBuildOutput]) -> String {
    if outputs.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(&str, &str)> = outputs
        .iter()
        .map(|o| {
            let kind = match o.kind {
                BuildOutputKind::File => "file",
                BuildOutputKind::Dir => "dir",
            };
            (o.spec.as_str(), kind)
        })
        .collect();
    pairs.sort_unstable();
    let mut hasher = Sha256::new();
    for (spec, kind) in pairs {
        hasher.update(kind.as_bytes());
        hasher.update([0u8]);
        hasher.update(spec.as_bytes());
        hasher.update([0u8]);
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub fn build_receipt_path(plugin_data_dir: &Path) -> PathBuf {
    plugin_data_dir.join("build-receipt.toml")
}

pub enum ReceiptLoad {
    Missing,
    Invalid(String),
    Valid(LocalBuildReceipt),
}

pub fn load_build_receipt(plugin_data_dir: &Path) -> Result<ReceiptLoad, RexipeError> {
    let path = build_receipt_path(plugin_data_dir);
    let raw = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(ReceiptLoad::Missing),
        Err(source) => return Err(RexipeError::Io { path, source }),
    };
    match LocalBuildReceipt::parse_toml(&raw) {
        Ok(receipt) => Ok(ReceiptLoad::Valid(receipt)),
        Err(err) => Ok(ReceiptLoad::Invalid(err)),
    }
}

pub fn remove_build_receipt(plugin_data_dir: &Path) -> Result<(), RexipeError> {
    let path = build_receipt_path(plugin_data_dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(RexipeError::Io { path, source }),
    }
}

fn output_exists_within_boundary(
    output: &ResolvedBuildOutput,
    plugin_root: &Path,
    plugin_data_dir: &Path,
) -> bool {
    let bin_dir;
    let base = if output.spec.starts_with("$BIN_DIR/") {
        bin_dir = plugin_data_dir.join("bin");
        bin_dir.as_path()
    } else if output.spec.starts_with("$DATA_DIR/") {
        plugin_data_dir
    } else {
        plugin_root
    };
    let Ok(meta) = fs::metadata(&output.path) else {
        return false;
    };
    let kind_ok = match output.kind {
        BuildOutputKind::File => meta.is_file(),
        BuildOutputKind::Dir => meta.is_dir(),
    };
    if !kind_ok {
        return false;
    }
    let (Ok(canon_base), Ok(canon_target)) = (fs::canonicalize(base), fs::canonicalize(&output.path))
    else {
        return false;
    };
    canon_target.starts_with(&canon_base)
        && canon_target != canon_base
        && (!output.spec.starts_with("$BIN_DIR/")
            || fs::canonicalize(plugin_data_dir)
                .is_ok_and(|data_root| canon_base.starts_with(data_root)))
}

pub fn missing_build_outputs(
    outputs: &[ResolvedBuildOutput],
    plugin_root: &Path,
    plugin_data_dir: &Path,
) -> Vec<String> {
    outputs
        .iter()
        .filter(|output| !output_exists_within_boundary(output, plugin_root, plugin_data_dir))
        .map(|output| output.spec.clone())
        .collect()
}

pub fn evaluate_build_readiness(
    plugin: &ResolvedPlugin,
    locked: Option<&LockedPlugin>,
    current_rev: Option<&str>,
    is_local: bool,
) -> Result<BuildReadiness, RexipeError> {
    if is_local {
        return Ok(BuildReadiness {
            status: BuildStatus::NotRequired,
            missing_outputs: Vec::new(),
            reason: None,
        });
    }
    let build_hash = compute_build_steps_hash(plugin.build_steps());
    if build_hash.is_empty() {
        return Ok(BuildReadiness {
            status: BuildStatus::NotRequired,
            missing_outputs: Vec::new(),
            reason: None,
        });
    }

    let missing = missing_build_outputs(&plugin.build_outputs, &plugin.plugin_dir, &plugin.data_dir);
    let expected_rev = current_rev.or_else(|| locked.map(|entry| entry.rev.as_str()));
    let Some(rev) = expected_rev.filter(|r| !r.is_empty()) else {
        return Ok(BuildReadiness {
            status: BuildStatus::PendingBuild,
            missing_outputs: missing,
            reason: Some("no locked revision".to_string()),
        });
    };

    let receipt = match load_build_receipt(&plugin.data_dir)? {
        ReceiptLoad::Missing => {
            return Ok(BuildReadiness {
                status: BuildStatus::PendingBuild,
                missing_outputs: missing,
                reason: Some("no local build receipt for this data directory".to_string()),
            });
        }
        ReceiptLoad::Invalid(err) => {
            return Ok(BuildReadiness {
                status: BuildStatus::PendingBuild,
                missing_outputs: missing,
                reason: Some(format!("invalid local build receipt: {err}")),
            });
        }
        ReceiptLoad::Valid(receipt) => receipt,
    };

    let platform = current_platform_key();
    let outputs_hash = compute_build_outputs_hash(&plugin.build_outputs);

    if receipt.id != plugin.id {
        return Ok(BuildReadiness {
            status: BuildStatus::PendingBuild,
            missing_outputs: missing,
            reason: Some("local build receipt plugin id mismatch".to_string()),
        });
    }
    if receipt.rev != rev {
        return Ok(BuildReadiness {
            status: BuildStatus::PendingBuild,
            missing_outputs: missing,
            reason: Some("checkout revision changed since last local build".to_string()),
        });
    }
    if receipt.build_cmd_hash != build_hash {
        return Ok(BuildReadiness {
            status: BuildStatus::PendingBuild,
            missing_outputs: missing,
            reason: Some("build command changed since last local build".to_string()),
        });
    }
    if receipt.platform != platform {
        return Ok(BuildReadiness {
            status: BuildStatus::PendingBuild,
            missing_outputs: missing,
            reason: Some("platform changed since last local build".to_string()),
        });
    }
    if receipt.outputs_hash != outputs_hash {
        return Ok(BuildReadiness {
            status: BuildStatus::PendingBuild,
            missing_outputs: missing,
            reason: Some("declared build outputs changed since last local build".to_string()),
        });
    }
    if !missing.is_empty() {
        return Ok(BuildReadiness {
            status: BuildStatus::PendingBuild,
            missing_outputs: missing,
            reason: Some("declared build output missing".to_string()),
        });
    }

    let status = if plugin.build_outputs.is_empty() {
        BuildStatus::BuiltUnverified
    } else {
        BuildStatus::ArtifactsVerified
    };

    Ok(BuildReadiness {
        status,
        missing_outputs: Vec::new(),
        reason: None,
    })
}

pub fn make_build_receipt<S: AsRef<str>>(
    id: &PluginId,
    rev: &str,
    build_steps: &[S],
    outputs: &[ResolvedBuildOutput],
) -> LocalBuildReceipt {
    LocalBuildReceipt {
        schema: BUILD_RECEIPT_SCHEMA_VERSION,
        id: id.clone(),
        rev: rev.to_string(),
        build_cmd_hash: compute_build_steps_hash(build_steps),
        platform: current_platform_key(),
        outputs_hash: compute_build_outputs_hash(outputs),
        verified_outputs: outputs.iter().map(|o| o.spec.clone()).collect(),
    }
}

/// Extract plugin IDs listed in `manifest.plugins` of a generated `manifest.lua`.
pub fn manifest_ready_plugin_ids(manifest_lua: &str) -> BTreeSet<PluginId> {
    let mut ids = BTreeSet::new();
    let mut in_plugins = false;
    for line in manifest_lua.lines() {
        if !in_plugins {
            if line == "  plugins = {" {
                in_plugins = true;
            }
            continue;
        }
        if line == "  }," {
            break;
        }
        if let Some(rest) = line.strip_prefix("      id = \"") {
            if let Some(raw_id) = rest.strip_suffix("\",") {
                if let Ok(id) = PluginId::new(raw_id) {
                    ids.insert(id);
                }
            }
        }
    }
    ids
}

