use crate::error::RexipeError;
use crate::model::ir::{validate_plugin_loading, AdapterKind, InitProtocol};
use crate::model::source::{
    validate_branch_name, PluginId, PluginSource, VersionTarget,
};
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut, Item, Table};

/// Loading fields written by add. Exactly one of adapter or recipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDeclaration {
    pub adapter: Option<AdapterKind>,
    pub recipe: Option<String>,
    pub main: Option<String>,
    pub entry: Option<String>,
    pub init: Option<InitProtocol>,
}

pub fn add_plugin_declaration(
    raw: &str,
    id: &PluginId,
    source: &PluginSource,
    target: &VersionTarget,
    build: Option<&str>,
    declaration: &PluginDeclaration,
) -> Result<String, RexipeError> {
    validate_plugin_loading(
        declaration.adapter,
        declaration.recipe.as_deref(),
        declaration.main.as_deref(),
        declaration.entry.as_deref(),
        declaration.init,
    )
    .map_err(RexipeError::Config)?;

    let mut doc: DocumentMut = raw
        .parse()
        .map_err(|e| RexipeError::Config(format!("failed to parse plugins.toml: {e}")))?;

    if !doc.contains_key("schema") {
        doc["schema"] = value(1);
    }

    if !doc.contains_key("plugins") {
        let mut plugins_table = Table::new();
        plugins_table.set_implicit(true);
        doc["plugins"] = Item::Table(plugins_table);
    }

    let plugins = doc["plugins"]
        .as_table_mut()
        .ok_or_else(|| RexipeError::Config("[plugins] must be a TOML table".to_string()))?;

    if plugins.contains_key(id.as_str()) {
        return Err(RexipeError::Config(format!(
            "plugin '{id}' already exists in plugins.toml"
        )));
    }

    let mut entry = Table::new();
    entry["source"] = value(source.canonical_string());
    match target {
        VersionTarget::Default => {}
        VersionTarget::Version(version) => {
            entry["version"] = value(version.to_string());
        }
        VersionTarget::Branch(branch) => {
            let branch = validate_branch_name(branch)?;
            entry["branch"] = value(branch);
        }
    }
    if let Some(cmd) = build.map(str::trim).filter(|c| !c.is_empty()) {
        entry["build"] = value(cmd);
    }
    if let Some(adapter) = declaration.adapter {
        entry["adapter"] = value(adapter.as_str());
    }
    if let Some(recipe) = declaration.recipe.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        entry["recipe"] = value(recipe);
    }
    if let Some(main) = declaration.main.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        entry["main"] = value(main);
    }
    if let Some(file) = declaration.entry.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        entry["entry"] = value(file);
    }
    if let Some(init) = declaration.init {
        entry["init"] = value(init.as_str());
    }
    plugins.insert(id.as_str(), Item::Table(entry));

    Ok(doc.to_string())
}

/// Rewrite a plugin's target keys while preserving surrounding comments and decor.
pub fn set_plugin_target_in_toml(
    raw: &str,
    id: &PluginId,
    target: &VersionTarget,
) -> Result<String, RexipeError> {
    let mut doc: DocumentMut = raw
        .parse()
        .map_err(|e| RexipeError::Config(format!("failed to parse plugins.toml: {e}")))?;
    let plugins = doc
        .get_mut("plugins")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| RexipeError::Config(format!("plugin '{id}' not found in plugins.toml")))?;
    let entry = plugins
        .get_mut(id.as_str())
        .and_then(Item::as_table_mut)
        .ok_or_else(|| RexipeError::Config(format!("plugin '{id}' not found in plugins.toml")))?;

    let (new_key, new_value) = match target {
        VersionTarget::Default => (None, None),
        VersionTarget::Version(version) => (Some("version"), Some(version.to_string())),
        VersionTarget::Branch(branch) => (Some("branch"), Some(validate_branch_name(branch)?)),
    };
    match (new_key, new_value) {
        (None, _) => {
            entry.remove("version");
            entry.remove("branch");
        }
        (Some(key), Some(text)) => {
            let other_key = if key == "version" {
                "branch"
            } else {
                "version"
            };
            if entry.contains_key(key) {
                // Replace in place so key order and both key/value comments survive.
                let decor = entry
                    .get(key)
                    .and_then(Item::as_value)
                    .map(|value| value.decor().clone());
                let mut item = value(text);
                if let Some(decor) = decor {
                    if let Some(value) = item.as_value_mut() {
                        *value.decor_mut() = decor;
                    }
                }
                entry.insert(key, item);
                entry.remove(other_key);
            } else {
                // Switching keys: carry the old key's comments and inline decor.
                let value_decor = entry
                    .get(other_key)
                    .and_then(Item::as_value)
                    .map(|value| value.decor().clone());
                let key_decor = entry
                    .key_mut(other_key)
                    .map(|key_mut| key_mut.leaf_decor().clone());
                entry.remove(other_key);
                entry.remove(key);
                let mut item = value(text);
                if let Some(decor) = value_decor {
                    if let Some(value) = item.as_value_mut() {
                        *value.decor_mut() = decor;
                    }
                }
                entry.insert(key, item);
                if let Some(decor) = key_decor {
                    if let Some(mut key_mut) = entry.key_mut(key) {
                        *key_mut.leaf_decor_mut() = decor;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(doc.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TargetDeclarationUndo {
    pub id: PluginId,
    pub declaration: PathBuf,
    pub source: PluginSource,
    pub before: VersionTarget,
    pub expected_after: VersionTarget,
}

impl TargetDeclarationUndo {
    pub fn validate_and_render(
        &self,
        raw: &str,
        actual_declaration: &Path,
        is_fragment: bool,
    ) -> Result<String, RexipeError> {
        if actual_declaration != self.declaration {
            return Err(RexipeError::Drift(format!(
                "cannot restore target for plugin '{}': declaration moved from {} to {}",
                self.id,
                self.declaration.display(),
                actual_declaration.display()
            )));
        }
        let spec = parse_declaration_spec(raw, &self.id, is_fragment)?;
        if spec.source != self.source {
            return Err(RexipeError::Drift(format!(
                "cannot restore target for plugin '{}': source changed from '{}' to '{}'",
                self.id, self.source, spec.source
            )));
        }
        let current = spec.target();
        if current != self.expected_after {
            return Err(RexipeError::Drift(format!(
                "cannot restore target for plugin '{}': declaration target was edited from '{}' to '{}'",
                self.id, self.expected_after, current
            )));
        }
        set_and_verify_plugin_target(raw, &self.id, &self.before, is_fragment)
    }
}

pub fn set_and_verify_plugin_target(
    raw: &str,
    id: &PluginId,
    target: &VersionTarget,
    is_fragment: bool,
) -> Result<String, RexipeError> {
    let updated = set_plugin_target_in_toml(raw, id, target)?;
    let parsed = parse_declaration_spec(&updated, id, is_fragment)?;
    if parsed.target() != *target {
        return Err(RexipeError::Config(format!(
            "failed to set target for plugin '{id}'"
        )));
    }
    Ok(updated)
}

fn parse_declaration_spec(
    raw: &str,
    id: &PluginId,
    is_fragment: bool,
) -> Result<crate::model::config::UserPluginSpec, RexipeError> {
    let mut plugins = if is_fragment {
        crate::model::config::PluginFragment::parse_toml(raw)
            .map_err(RexipeError::Config)?
            .plugins
    } else {
        crate::model::config::UserConfig::parse_toml(raw)
            .map_err(RexipeError::Config)?
            .plugins
    };
    plugins.remove(id).ok_or_else(|| {
        RexipeError::Drift(format!(
            "cannot restore target for plugin '{id}': declaration entry is missing"
        ))
    })
}

pub fn remove_plugin_from_toml(raw: &str, id: &PluginId) -> Result<String, RexipeError> {
    let mut doc: DocumentMut = raw
        .parse()
        .map_err(|e| RexipeError::Config(format!("failed to parse plugins.toml: {e}")))?;

    let plugins = doc
        .get_mut("plugins")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| RexipeError::Config(format!("plugin '{id}' not found in plugins.toml")))?;

    if plugins.remove(id.as_str()).is_none() {
        return Err(RexipeError::Config(format!(
            "plugin '{id}' not found in plugins.toml"
        )));
    }

    Ok(doc.to_string())
}

pub fn set_plugin_bool_field(
    raw: &str,
    id: &PluginId,
    field: &str,
    val: bool,
) -> Result<String, RexipeError> {
    let mut doc: DocumentMut = raw
        .parse()
        .map_err(|e| RexipeError::Config(format!("failed to parse plugins.toml: {e}")))?;

    let plugins = doc
        .get_mut("plugins")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| RexipeError::Config(format!("plugin '{id}' not found in plugins.toml")))?;

    let entry = plugins
        .get_mut(id.as_str())
        .and_then(Item::as_table_mut)
        .ok_or_else(|| RexipeError::Config(format!("plugin '{id}' not found in plugins.toml")))?;

    entry[field] = value(val);
    Ok(doc.to_string())
}
