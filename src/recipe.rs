use crate::model::plugin_manifest::NativePluginManifest;
use crate::model::source::PluginSource;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fs;
use std::path::Path;

const BUILTINS: &[(&str, &str)] = &[(
    "builtin:germsvel/rex-reviewer",
    include_str!("../recipes/germsvel/rex-reviewer.toml"),
)];

pub fn builtin_for(source: &PluginSource) -> Option<&'static str> {
    let PluginSource::GitHub { owner, repo, subdir: None } = source else {
        return None;
    };
    let name = format!("builtin:{owner}/{repo}");
    BUILTINS.iter().find(|(key, _)| key.eq_ignore_ascii_case(&name)).map(|(key, _)| *key)
}

pub fn load(reference: &str, config_dir: &Path) -> Result<(NativePluginManifest, String), String> {
    let text = if let Some(relative) = reference.strip_prefix("path:") {
        let path = Path::new(relative);
        if path.is_absolute() || relative.is_empty() {
            return Err(format!("recipe {reference} must be relative to the config directory"));
        }
        let base = config_dir.canonicalize().map_err(|e| format!("recipe {reference}: {e}"))?;
        let file = base.join(path).canonicalize().map_err(|e| format!("recipe {reference}: {e}"))?;
        if !file.starts_with(&base) || !file.is_file() {
            return Err(format!("recipe {reference} must name a file inside the config directory"));
        }
        Cow::Owned(fs::read_to_string(file).map_err(|e| format!("recipe {reference}: {e}"))?)
    } else {
        let (_, text) = BUILTINS.iter().find(|(name, _)| *name == reference)
            .ok_or_else(|| format!("unknown recipe '{reference}', expected builtin:owner/repo or path:relative-file"))?;
        Cow::Borrowed(*text)
    };
    let manifest = NativePluginManifest::parse_toml(&text).map_err(|e| format!("recipe {reference}: {e}"))?;
    Ok((manifest, format!("sha256:{}", hex::encode(Sha256::digest(text.as_bytes())))))
}
