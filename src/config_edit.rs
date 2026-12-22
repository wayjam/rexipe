use crate::error::RexipeError;
use crate::model::source::{PluginId, PluginSource, VersionSpec};
use toml_edit::{value, DocumentMut, Item, Table};

pub fn add_plugin_to_toml(
    raw: &str,
    id: &PluginId,
    source: &PluginSource,
    version: Option<&VersionSpec>,
    build: Option<&str>,
) -> Result<String, RexipeError> {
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
    if let Some(ver) = version {
        entry["version"] = value(ver.to_string());
    }
    if let Some(cmd) = build.map(str::trim).filter(|c| !c.is_empty()) {
        entry["build"] = value(cmd);
    }
    plugins.insert(id.as_str(), Item::Table(entry));

    Ok(doc.to_string())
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
