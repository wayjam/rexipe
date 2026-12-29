use super::paths::{
    load_lockfile, load_user_config, plugin_checkout_installed, resolve_effective_plugin_root,
    skipped_plugin_ids, RuntimePaths,
};
use super::transaction::{
    collect_active_specs, commit_generation_and_reload, Discovery, GenerationBackup,
};
use crate::adapter::AdapterRegistry;
use crate::build_state::{
    build_receipt_path, evaluate_build_readiness, format_build_cmd_display, make_build_receipt,
    missing_build_outputs, remove_build_receipt, ResolvedBuildOutput,
};
use crate::error::RexipeError;
use crate::fs_util::ProcessLock;
use crate::git::GitRunner;
use crate::model::config::{TargetOs, UserConfig};
use crate::model::history::HistoryOperation;
use crate::model::ir::ResolvedPlugin;
use crate::model::source::PluginId;
use crate::progress::{NoopSink, ProgressEvent, ProgressSink};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;

#[derive(Debug, Serialize, Deserialize)]
pub struct BuildEntry {
    pub id: String,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
    pub rev: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BuildReport {
    pub built: Vec<BuildEntry>,
    pub skipped: Vec<String>,
    pub reloaded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildPlanItem {
    pub id: String,
    pub rev: String,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
    pub source: String,
    pub cwd: PathBuf,
    pub data_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    pub requires_approval: bool,
}

impl BuildPlanItem {
    pub fn command_steps(&self) -> Vec<&str> {
        if !self.steps.is_empty() {
            self.steps.iter().map(String::as_str).collect()
        } else {
            vec![self.cmd.as_str()]
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BuildPlan {
    pub target: Option<String>,
    pub force: bool,
    pub plan_hash: String,
    pub entries: Vec<BuildPlanItem>,
    pub skipped: Vec<String>,
}

pub struct BuildOptions<'a> {
    pub target_id: Option<&'a str>,
    pub approve: bool,
    pub force: bool,
    pub no_reload: bool,
    pub stream_output: bool,
    pub expect_plan: Option<&'a str>,
}

pub fn cmd_build(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    approve: bool,
    force: bool,
    no_reload: bool,
) -> Result<BuildReport, RexipeError> {
    let opts = BuildOptions {
        target_id,
        approve,
        force,
        no_reload,
        stream_output: false,
        expect_plan: None,
    };
    cmd_build_with_sink(paths, &opts, &mut NoopSink)
}

pub fn cmd_build_plan(
    paths: &RuntimePaths,
    target_id: Option<&str>,
    force: bool,
) -> Result<BuildPlan, RexipeError> {
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    Ok(prepare(paths, target_id, force)?.plan)
}

pub(super) fn pending_builds(plugins: &[ResolvedPlugin]) -> Vec<String> {
    plugins
        .iter()
        .filter(|plugin| !plugin.ready && plugin.has_build())
        .map(|plugin| plugin.id.to_string())
        .collect()
}

struct PreparedPlanItem {
    id: PluginId,
    steps: Vec<String>,
    outputs: Vec<ResolvedBuildOutput>,
    plan: BuildPlanItem,
}

struct PreparedBuild {
    cfg: UserConfig,
    plugins: Vec<ResolvedPlugin>,
    items: Vec<PreparedPlanItem>,
    plan: BuildPlan,
}

fn prepare(
    paths: &RuntimePaths,
    target: Option<&str>,
    force: bool,
) -> Result<PreparedBuild, RexipeError> {
    let cfg = load_user_config(&paths.config_path)?;
    let os = TargetOs::current();
    let specs = collect_active_specs(paths, &cfg, os, Discovery::RequireComplete)?;
    let filter = target
        .into_iter()
        .flat_map(|ids| ids.split(','))
        .map(PluginId::new)
        .collect::<Result<BTreeSet<_>, _>>()?;
    for id in &filter {
        if !specs.contains_key(id) {
            return Err(RexipeError::Config(format!(
                "plugin '{id}' is not declared in {}",
                paths.config_path.display()
            )));
        }
    }
    let lock = load_lockfile(&paths.lockfile_path)?.ok_or_else(|| {
        RexipeError::Drift(format!(
            "missing lockfile at {}; run sync first",
            paths.lockfile_path.display()
        ))
    })?;
    let registry = AdapterRegistry::default();
    let config_dir = paths.config_dir();
    let mut plugins = Vec::new();
    let mut entries = Vec::new();
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    for (id, (spec, _)) in &specs {
        if !spec.enabled || !spec.applies_to_os(os) {
            continue;
        }
        let data_dir = paths.plugin_data_dir(id);
        let (root, dev) = resolve_effective_plugin_root(paths, &cfg, id, spec)?;
        if !plugin_checkout_installed(paths, id, spec, &root, dev) {
            return Err(RexipeError::Drift(format!(
                "plugin '{id}' checkout missing or invalid at {}; run sync first",
                root.display()
            )));
        }
        let mut plugin = registry.resolve(id, spec, &root, &data_dir, &config_dir)?;
        if !dev && !spec.source.is_local() {
            plugin.checkout_dir = paths.store_dir().join(id.as_str());
            let locked = lock.find(id);
            plugin.commit = locked.map(|entry| entry.rev.clone());
            let selected = filter.is_empty() || filter.contains(id);
            if !plugin.build_steps.is_empty() {
                if selected {
                    let entry = locked.ok_or_else(|| {
                        RexipeError::Drift(format!(
                            "plugin '{id}' missing from lockfile; run sync first"
                        ))
                    })?;
                    let head = GitRunner::validate_checkout(&plugin.checkout_dir)?;
                    if head != entry.rev || entry.source != spec.source {
                        return Err(RexipeError::Drift(format!(
                            "plugin '{id}' checkout or source differs from locked rev ({}); run sync first",
                            entry.rev
                        )));
                    }
                    entry.check_loading(&plugin)?;
                    let readiness =
                        evaluate_build_readiness(&plugin, Some(entry), Some(&head), false)?;
                    let pending = readiness.needs_build();
                    if force || pending {
                        let output_specs: Vec<String> = plugin
                            .build_outputs
                            .iter()
                            .map(|output| output.spec.clone())
                            .collect();
                        let cmd = format_build_cmd_display(&plugin.build_steps)
                            .expect("non-empty build steps always format");
                        let plan_steps = if plugin.build_steps.len() > 1 {
                            plugin.build_steps.clone()
                        } else {
                            Vec::new()
                        };
                        let requires_approval = pending || plugin.build_steps.len() > 1;
                        let plan_item = BuildPlanItem {
                            id: id.to_string(),
                            rev: head,
                            cmd,
                            steps: plan_steps,
                            source: spec.source.canonical_string(),
                            cwd: root,
                            data_dir,
                            outputs: output_specs,
                            requires_approval,
                        };
                        items.push(PreparedPlanItem {
                            id: id.clone(),
                            steps: plugin.build_steps.clone(),
                            outputs: plugin.build_outputs.clone(),
                            plan: plan_item.clone(),
                        });
                        entries.push(plan_item);
                        plugin.ready = true;
                    } else {
                        plugin.ready = true;
                        skipped.push(id.to_string());
                    }
                } else {
                    let readiness = evaluate_build_readiness(&plugin, locked, None, false)?;
                    plugin.ready = readiness.is_ready();
                }
            } else if selected {
                skipped.push(id.to_string());
            }
        }
        plugins.push(plugin);
    }
    let target = target.map(|_| filter.iter().map(PluginId::as_str).collect::<Vec<_>>().join(","));
    let bytes = serde_json::to_vec(&("rexipe-build-v1", &target, force, &entries))
        .map_err(|e| RexipeError::Runtime(e.to_string()))?;
    let plan_hash = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
    let plan = BuildPlan {
        target,
        force,
        plan_hash,
        entries,
        skipped,
    };
    Ok(PreparedBuild {
        cfg,
        plugins,
        items,
        plan,
    })
}

pub fn cmd_build_with_sink(
    paths: &RuntimePaths,
    options: &BuildOptions<'_>,
    sink: &mut dyn ProgressSink,
) -> Result<BuildReport, RexipeError> {
    if options.expect_plan.is_some() && !options.approve {
        return Err(RexipeError::Config("--expect-plan requires --yes".into()));
    }
    let _lock = ProcessLock::acquire(&paths.data_dir)?;
    let PreparedBuild {
        cfg,
        plugins,
        items,
        plan,
    } = prepare(paths, options.target_id, options.force)?;
    if let Some(expected) = options.expect_plan {
        if expected != plan.plan_hash {
            return Err(RexipeError::PlanChanged {
                expected: expected.into(),
                actual: plan.plan_hash,
            });
        }
    }
    if !options.approve {
        if let Some(item) = plan.entries.iter().find(|item| item.requires_approval) {
            if item.steps.len() > 1 {
                let summary = item
                    .steps
                    .iter()
                    .enumerate()
                    .map(|(idx, step)| format!("[{}/{}] {step}", idx + 1, item.steps.len()))
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(RexipeError::Drift(format!(
                    "plugin '{}' requires confirmation before running {} build steps ({summary}); re-run with --yes",
                    item.id,
                    item.steps.len()
                )));
            }
            return Err(RexipeError::Drift(format!(
                "plugin '{}' requires confirmation before running build command '{}'; re-run with --yes",
                item.id, item.cmd
            )));
        }
    }
    let mut built = Vec::new();
    let mut receipts_to_commit = Vec::new();
    for prepared in items {
        let item = prepared.plan;
        fs::create_dir_all(&item.data_dir).map_err(|source| RexipeError::Io {
            path: item.data_dir.clone(),
            source,
        })?;
        // Invalidate any prior local receipt before running the command so a
        // failed rebuild at the same commit cannot leave stale readiness behind.
        remove_build_receipt(&item.data_dir)?;
        sink.emit(ProgressEvent::StageStart {
            id: item.id.clone(),
            stage: "build".into(),
        });
        let result =
            execute_steps(&item, &prepared.steps, options.stream_output, sink).and_then(|()| {
                let missing = missing_build_outputs(&prepared.outputs, &item.cwd, &item.data_dir);
                if missing.is_empty() {
                    Ok(())
                } else {
                    Err(RexipeError::Runtime(format!(
                        "build for '{}' finished but declared output(s) missing: {}",
                        item.id,
                        missing.join(", ")
                    )))
                }
            });
        let detail = match &result {
            Ok(()) => format!("rev {}", item.rev),
            Err(e) => format!("failed: {e}"),
        };
        sink.emit(ProgressEvent::StageDone {
            id: item.id.clone(),
            stage: "build".into(),
            detail,
        });
        result?;
        let receipt = make_build_receipt(&prepared.id, &item.rev, &prepared.steps, &prepared.outputs);
        let receipt_text = receipt.to_toml_string().map_err(RexipeError::Runtime)?;
        receipts_to_commit.push((build_receipt_path(&item.data_dir), receipt_text));
        built.push(BuildEntry {
            id: item.id,
            cmd: item.cmd,
            steps: item.steps,
            rev: item.rev,
        });
    }
    let reloaded = if built.is_empty() {
        false
    } else {
        let skipped = skipped_plugin_ids(&cfg, TargetOs::current());
        GenerationBackup::run(|backup| {
            for (receipt_path, receipt_text) in &receipts_to_commit {
                backup.replace(receipt_path.clone(), Some(receipt_text.as_str()), None)?;
            }
            commit_generation_and_reload(
                backup,
                paths,
                &cfg,
                plugins,
                &skipped,
                None,
                options.no_reload,
                HistoryOperation::Build,
                options.target_id.map(|id| format!("build {id}")),
            )
        })?
    };
    Ok(BuildReport {
        built,
        skipped: plan.skipped,
        reloaded,
    })
}

fn execute_steps(
    item: &BuildPlanItem,
    steps: &[String],
    inherit: bool,
    sink: &mut dyn ProgressSink,
) -> Result<(), RexipeError> {
    let total = steps.len();
    for (idx, step_cmd) in steps.iter().enumerate() {
        let step_num = idx + 1;
        if total > 1 {
            let stage = format!("build {step_num}/{total}");
            sink.emit(ProgressEvent::StageStart {
                id: item.id.clone(),
                stage: stage.clone(),
            });
            let step_res = execute_step(item, step_cmd, step_num, total, inherit, sink);
            let detail = match &step_res {
                Ok(()) => "ok".into(),
                Err(e) => format!("failed: {e}"),
            };
            sink.emit(ProgressEvent::StageDone {
                id: item.id.clone(),
                stage,
                detail,
            });
            step_res?;
        } else {
            execute_step(item, step_cmd, step_num, total, inherit, sink)?;
        }
    }
    Ok(())
}

fn execute_step(
    item: &BuildPlanItem,
    step_cmd: &str,
    step_num: usize,
    total_steps: usize,
    inherit: bool,
    sink: &mut dyn ProgressSink,
) -> Result<(), RexipeError> {
    let id = &item.id;
    let mut cmd = Command::new("sh");
    cmd.args(["-c", step_cmd])
        .current_dir(&item.cwd)
        .env("REXIPE_PLUGIN_ID", id)
        .env("REXIPE_PLUGIN_DIR", &item.cwd)
        .env("REXIPE_DATA_DIR", &item.data_dir)
        .env("REXIPE_BIN_DIR", item.data_dir.join("bin"))
        .stdin(Stdio::null());
    if inherit {
        if total_steps > 1 {
            eprintln!("[rexipe] building '{id}' ({step_num}/{total_steps}): {step_cmd}");
        } else {
            eprintln!("[rexipe] building '{id}': {step_cmd}");
        }
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|e| {
        if total_steps > 1 {
            RexipeError::Runtime(format!(
                "failed to run build step {step_num}/{total_steps} for '{id}': {e} ({step_cmd})"
            ))
        } else {
            RexipeError::Runtime(format!("failed to run build for '{id}': {e}"))
        }
    })?;
    let mut tail = VecDeque::new();
    let mut read_result = Ok(());
    if let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) {
        let (tx, rx) = mpsc::sync_channel(32);
        let tx_out = tx.clone();
        let out = thread::spawn(move || drain(stdout, "stdout", tx_out));
        let err = thread::spawn(move || drain(stderr, "stderr", tx));
        for (stream, line) in rx {
            if tail.len() == 20 {
                tail.pop_front();
            }
            tail.push_back(line.clone());
            sink.emit(ProgressEvent::OutputLine {
                id: id.clone(),
                stream: stream.into(),
                line,
            });
        }
        read_result = out
            .join()
            .expect("stdout reader panicked")
            .and(err.join().expect("stderr reader panicked"));
    }
    let status = child.wait().map_err(|e| {
        if total_steps > 1 {
            RexipeError::Runtime(format!(
                "failed to wait for build step {step_num}/{total_steps} '{id}': {e}"
            ))
        } else {
            RexipeError::Runtime(format!("failed to wait for build '{id}': {e}"))
        }
    })?;
    read_result.map_err(|e| RexipeError::Runtime(format!("reading output for '{id}': {e}")))?;
    if !status.success() {
        if total_steps > 1 {
            return Err(RexipeError::Runtime(format!(
                "build step {step_num}/{total_steps} failed for '{id}' ({status}): {step_cmd}\n{}",
                tail.make_contiguous().join("\n")
            )));
        }
        return Err(RexipeError::Runtime(format!(
            "build failed for '{id}' ({status}): {step_cmd}\n{}",
            tail.make_contiguous().join("\n")
        )));
    }
    Ok(())
}

fn drain(
    pipe: impl Read,
    stream: &'static str,
    tx: mpsc::SyncSender<(&'static str, String)>,
) -> io::Result<()> {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.by_ref().take(65536).read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
        }
        let line = String::from_utf8_lossy(&buf).into_owned();
        if tx.send((stream, line)).is_err() {
            return Ok(());
        }
    }
}
