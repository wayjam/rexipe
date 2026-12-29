use crate::commands::{load_user_config, RuntimePaths};
use crate::manifest_gen::generation_id;
use crate::rex_api::find_rex_binary;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadState {
    Registered,
    Loading,
    Loaded,
    Failed,
    Blocked,
    Disabled,
    PendingBuild,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BindingConflict {
    pub key: String,
    #[serde(default, alias = "existingKey")]
    pub existing_key: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
}

use crate::manager::inspection::TimingSource;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RuntimeInfo {
    pub state: LoadState,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default, alias = "bindingConflicts")]
    pub binding_conflicts: Vec<BindingConflict>,
    #[serde(default)]
    pub load_phase: Option<String>,
    #[serde(default)]
    pub load_ms: Option<f64>,
    #[serde(default)]
    pub timing_source: Option<TimingSource>,
    #[serde(default)]
    pub actions: Vec<String>,
}

impl RuntimeInfo {
    pub fn new(state: LoadState) -> Self {
        Self {
            state,
            error: None,
            binding_conflicts: Vec::new(),
            load_phase: None,
            load_ms: None,
            timing_source: None,
            actions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerMeta {
    pub endpoint: Option<String>,
    pub instance_id: Option<String>,
    pub config_generation: Option<u64>,
    pub config_hash: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Snapshot {
    #[default]
    Unknown,
    PendingReload {
        server: ServerMeta,
    },
    Current {
        plugins: BTreeMap<String, RuntimeInfo>,
        server: ServerMeta,
    },
}

#[derive(Deserialize)]
struct Report {
    generation: String,
    #[serde(alias = "configPath")]
    config_path: PathBuf,
    #[serde(alias = "lockfilePath")]
    lockfile_path: PathBuf,
    #[serde(alias = "dataDir")]
    data_dir: PathBuf,
    plugins: BTreeMap<String, RuntimeInfo>,
    #[serde(default, alias = "rexEndpoint")]
    rex_endpoint: Option<String>,
    #[serde(default, alias = "rexInstanceId")]
    rex_instance_id: Option<String>,
    #[serde(default, alias = "rexConfigGeneration")]
    rex_config_generation: Option<u64>,
    #[serde(default, alias = "rexConfigHash")]
    rex_config_hash: Option<String>,
}

fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    a == b
        || fs::canonicalize(a)
            .ok()
            .zip(fs::canonicalize(b).ok())
            .is_some_and(|(a, b)| a == b)
}

pub(super) struct Probe {
    pub child: Child,
    pub requested_endpoint: Option<String>,
}

pub(super) fn start() -> Option<Probe> {
    let mut cmd = Command::new(find_rex_binary()?);
    let requested_endpoint = std::env::var("REX_SERVER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(endpoint) = &requested_endpoint {
        // Explicit --server prevents Rex from falling back to another server if REX_SERVER is down.
        cmd.arg(format!("--server={endpoint}"));
    }
    cmd.args([
        "--autostart=false",
        "--timeout=1500ms",
        "api",
        "call",
        "client.action",
        r#"{"action":"rexipe_runtime"}"#,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    Some(Probe {
        child: cmd.spawn().ok()?,
        requested_endpoint,
    })
}

pub(super) fn decode(
    paths: &RuntimePaths,
    requested_endpoint: Option<&str>,
    bytes: &[u8],
) -> Option<Snapshot> {
    #[derive(Deserialize)]
    struct Reply {
        result: Report,
    }
    let report = serde_json::from_slice::<Reply>(bytes).ok()?.result;
    if !same_path(&report.config_path, &paths.config_path)
        || !same_path(&report.lockfile_path, &paths.lockfile_path)
        || !same_path(&report.data_dir, &paths.data_dir)
    {
        return None;
    }
    if let (Some(requested), Some(actual)) = (requested_endpoint, report.rex_endpoint.as_deref()) {
        if requested != actual {
            return None;
        }
    }
    let server = ServerMeta {
        endpoint: report.rex_endpoint,
        instance_id: report.rex_instance_id,
        config_generation: report.rex_config_generation,
        config_hash: report.rex_config_hash,
    };
    let manifest = fs::read_to_string(paths.manifest_path()).ok()?;
    let (body, stamp) = manifest.rsplit_once("  generation = ")?;
    let config = load_user_config(&paths.config_path).ok()?;
    let lock = match fs::read_to_string(&paths.lockfile_path) {
        Ok(lock) => lock,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(_) => return None,
    };
    let generation = generation_id(body, &config, &lock);
    let current = stamp == format!("\"{generation}\",\n}}\n");
    Some(if current && generation == report.generation {
        Snapshot::Current {
            plugins: report.plugins,
            server,
        }
    } else {
        Snapshot::PendingReload { server }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::cmd_sync;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn runtime_decode_checks_generation_paths_and_config_edits() {
        let work = TempDir::new().unwrap();
        let plugin = work.path().join("plugin");
        fs::create_dir(&plugin).unwrap();
        fs::write(plugin.join("init.lua"), "return {}").unwrap();
        fs::write(
            plugin.join("rexipe.toml"),
            "schema = 1\nname = \"sample\"\n[lua]\nentry = \"init.lua\"\n",
        )
        .unwrap();
        let paths = RuntimePaths {
            config_path: work.path().join("plugins.toml"),
            lockfile_path: work.path().join("plugins.lock"),
            data_dir: work.path().join("data"),
        };
        let config = format!(
            "schema = 1\n[plugins.sample]\nsource = \"path:{}\"\nadapter = \"native\"\n",
            plugin.display()
        );
        fs::write(&paths.config_path, &config).unwrap();
        cmd_sync(&paths, false, true).unwrap();
        let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
        let generation = manifest
            .rsplit_once("  generation = \"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let reply = |generation: &str, data_dir: &std::path::Path, endpoint: &str| {
            serde_json::to_vec(&json!({
                "result": {
                    "generation": generation,
                    "config_path": paths.config_path,
                    "lockfile_path": paths.lockfile_path,
                    "data_dir": data_dir,
                    "rex_endpoint": endpoint,
                    "rex_instance_id": "inst-1",
                    "rex_config_generation": 4,
                    "rex_config_hash": "abc123",
                    "plugins": {
                        "sample": {
                            "state": "failed",
                            "error": "boom",
                            "future_metric_ms": 12,
                            "load_phase": "setup",
                            "load_ms": 42.5,
                            "timing_source": "rex_monotonic",
                            "actions": ["sample_act"],
                            "binding_conflicts": [{"key": "ctrl+a", "owner": "other"}]
                        }
                    }
                }
            }))
            .unwrap()
        };

        let current = decode(
            &paths,
            Some("unix:///tmp/one.sock"),
            &reply(generation, &paths.data_dir, "unix:///tmp/one.sock"),
        )
        .unwrap();
        let Snapshot::Current { plugins, server } = current else {
            panic!("expected current snapshot, got {current:?}");
        };
        assert_eq!(plugins["sample"].state, LoadState::Failed);
        assert_eq!(plugins["sample"].error.as_deref(), Some("boom"));
        assert_eq!(plugins["sample"].binding_conflicts[0].key, "ctrl+a");
        assert_eq!(plugins["sample"].load_phase.as_deref(), Some("setup"));
        assert_eq!(plugins["sample"].load_ms, Some(42.5));
        assert_eq!(plugins["sample"].timing_source, Some(TimingSource::RexMonotonic));
        assert_eq!(plugins["sample"].actions, vec!["sample_act"]);
        assert_eq!(server.config_generation, Some(4));
        assert_eq!(server.endpoint.as_deref(), Some("unix:///tmp/one.sock"));

        // Mismatched server endpoint is rejected rather than leaking another server's state.
        assert_eq!(
            decode(
                &paths,
                Some("unix:///tmp/two.sock"),
                &reply(generation, &paths.data_dir, "unix:///tmp/one.sock"),
            ),
            None
        );

        assert!(matches!(
            decode(
                &paths,
                Some("unix:///tmp/one.sock"),
                &reply("stale", &paths.data_dir, "unix:///tmp/one.sock"),
            ),
            Some(Snapshot::PendingReload { .. })
        ));
        assert_eq!(
            decode(
                &paths,
                Some("unix:///tmp/one.sock"),
                &reply(generation, work.path(), "unix:///tmp/one.sock"),
            ),
            None
        );

        fs::write(&paths.config_path, format!("{config}opts = {{ a = 1 }}\n")).unwrap();
        assert!(matches!(
            decode(
                &paths,
                Some("unix:///tmp/one.sock"),
                &reply(generation, &paths.data_dir, "unix:///tmp/one.sock"),
            ),
            Some(Snapshot::PendingReload { .. })
        ));
    }
}
