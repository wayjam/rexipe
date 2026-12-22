use crate::error::RexipeError;
use crate::fs_util::unique_temp_path;
use crate::model::ir::ResolvedReleaseAsset;
use crate::model::source::PluginId;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::Command;

pub fn current_platform_key() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn normalize_sha256(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let hex_part = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid sha256 digest '{raw}'"));
    }
    Ok(hex_part.to_ascii_lowercase())
}

pub fn validate_asset_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("file://") {
        Ok(())
    } else {
        Err(format!(
            "unsupported release asset URL '{url}'; only https:// and file:// are allowed"
        ))
    }
}

pub fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    let bytes = fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

fn file_url_to_path(url: &str) -> Result<std::path::PathBuf, RexipeError> {
    let rest = url
        .strip_prefix("file://")
        .ok_or_else(|| RexipeError::Config(format!("invalid file URL '{url}'")))?;
    let path_str = if let Some(stripped) = rest.strip_prefix("localhost") {
        stripped
    } else {
        rest
    };
    if path_str.is_empty() {
        return Err(RexipeError::Config(format!("empty file URL path '{url}'")));
    }
    Ok(std::path::PathBuf::from(path_str))
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), std::io::Error> {
    Ok(())
}

/// Ensure a release asset is present at `asset.dest` and matches `asset.sha256`.
/// Returns `Ok(true)` if downloaded/updated, or `Ok(false)` if already verified.
pub fn ensure_release_asset(
    id: &PluginId,
    asset: &ResolvedReleaseAsset,
) -> Result<bool, RexipeError> {
    validate_asset_url(&asset.url).map_err(RexipeError::Config)?;
    let expected = normalize_sha256(&asset.sha256).map_err(RexipeError::Config)?;

    if asset.dest.is_file() {
        let actual = sha256_file(&asset.dest).map_err(|source| RexipeError::Io {
            path: asset.dest.clone(),
            source,
        })?;
        if actual == expected {
            return Ok(false);
        }
    }

    if let Some(parent) = asset.dest.parent() {
        fs::create_dir_all(parent).map_err(|source| RexipeError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let tmp = unique_temp_path(&asset.dest);
    if asset.url.starts_with("file://") {
        let src = file_url_to_path(&asset.url)?;
        if let Err(source) = fs::copy(&src, &tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(RexipeError::Io { path: src, source });
        }
    } else {
        let output = Command::new("curl")
            .args([
                "-fsSL",
                "--proto",
                "=https",
                "--tlsv1.2",
                "-o",
                &tmp.to_string_lossy(),
                &asset.url,
            ])
            .output()
            .map_err(|e| {
                let _ = fs::remove_file(&tmp);
                RexipeError::Runtime(format!(
                    "failed to invoke curl for plugin '{id}' release asset: {e}"
                ))
            })?;
        if !output.status.success() {
            let _ = fs::remove_file(&tmp);
            return Err(RexipeError::Runtime(format!(
                "failed to download release asset for '{id}' from {}: {}",
                asset.url,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }

    let actual = sha256_file(&tmp).map_err(|source| {
        let _ = fs::remove_file(&tmp);
        RexipeError::Io {
            path: tmp.clone(),
            source,
        }
    })?;
    if actual != expected {
        let _ = fs::remove_file(&tmp);
        return Err(RexipeError::Drift(format!(
            "release asset sha256 mismatch for plugin '{id}': expected {expected}, got {actual}"
        )));
    }

    if let Err(source) = set_executable(&tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(RexipeError::Io { path: tmp, source });
    }
    if let Err(source) = fs::File::open(&tmp).and_then(|f| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(RexipeError::Io { path: tmp, source });
    }
    if let Err(source) = fs::rename(&tmp, &asset.dest) {
        let _ = fs::remove_file(&tmp);
        return Err(RexipeError::Io {
            path: asset.dest.clone(),
            source,
        });
    }

    Ok(true)
}
