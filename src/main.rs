mod output;

use clap::{Parser, Subcommand};
use output::Output;
use rexipe::build_state::BuildStatus;
use rexipe::commands::{
    apply_restore, apply_update, apply_version, cmd_add_apply, cmd_add_plan, cmd_build_plan,
    cmd_build_with_sink, cmd_clean, cmd_doctor, cmd_history, cmd_init, cmd_list,
    cmd_outdated_with_sink, cmd_remove_many, cmd_rollback, cmd_service_disable,
    cmd_service_enable, cmd_service_run, cmd_service_status, cmd_set_plugin_flag, cmd_sync,
    cmd_sync_with_sink, cmd_update_with_sink, diff_update, load_user_config, preview_restore,
    preview_update, preview_version, AddOptions, BuildOptions, InitLuaStatus, PluginBoolField,
    RestorePlan, RuntimePaths, VersionPlan,
};
use rexipe::discovery::AddOverrides;
use rexipe::model::ir::{AdapterKind, InitProtocol};
use rexipe::error::RexipeError;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "rexipe",
    version,
    about = "Plugin manager for Superlogical Rex",
    after_help = "Run rexipe without a command in a terminal to open the Manager."
)]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[arg(long, global = true)]
    lockfile: Option<PathBuf>,

    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[arg(long, global = true)]
    json: bool,

    /// Write versioned NDJSON progress and a final result to stdout.
    #[arg(long, global = true, conflicts_with = "json")]
    json_events: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Open the interactive plugin manager in this terminal (or `--stdio` for Rex Block SDUI).
    Manager {
        /// Run the NDJSON SDUI worker over stdin/stdout for Rex 1.1 native Blocks.
        #[arg(long)]
        stdio: bool,
    },
    Init {
        #[arg(long)]
        no_sync: bool,
    },
    Sync {
        #[arg(long)]
        locked: bool,
        #[arg(long)]
        no_reload: bool,
        #[arg(long)]
        dry_run: bool,
    },
    Lock,
    Update {
        id: Option<String>,
        #[arg(long)]
        no_reload: bool,
    },
    Build {
        /// One plugin ID or a comma-separated selection. Omit for all plugins.
        id: Option<String>,
        #[arg(long)]
        yes: bool,
        /// Show the exact ordered build plan without running it.
        #[arg(long, conflicts_with_all = ["yes", "expect_plan"])]
        plan: bool,
        /// Reject changes since --plan before running any command.
        #[arg(long, requires = "yes", value_name = "HASH")]
        expect_plan: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        no_reload: bool,
    },
    Add {
        source: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long, conflicts_with = "branch")]
        version: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        build: Option<String>,
        #[arg(long, conflicts_with = "recipe", value_parser = parse_adapter_kind)]
        adapter: Option<AdapterKind>,
        #[arg(long, conflicts_with = "adapter")]
        recipe: Option<String>,
        #[arg(long)]
        main: Option<String>,
        #[arg(long)]
        entry: Option<String>,
        #[arg(long, value_parser = parse_init_protocol)]
        init: Option<InitProtocol>,
        #[arg(long, conflicts_with_all = ["yes", "expect_plan"])]
        plan: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long, requires = "yes", value_name = "HASH")]
        expect_plan: Option<String>,
        #[arg(long)]
        no_reload: bool,
    },
    #[command(hide = true)]
    UpdatePreview {
        ids: Vec<String>,
    },
    #[command(hide = true)]
    UpdateDiff {
        id: String,
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    #[command(hide = true)]
    UpdateApply {
        ids: Vec<String>,
        #[arg(long)]
        expect_plan: String,
        #[arg(long)]
        no_reload: bool,
    },
    #[command(hide = true)]
    VersionPreview {
        id: String,
        #[arg(long, conflicts_with = "branch")]
        version: Option<String>,
        #[arg(long)]
        branch: Option<String>,
    },
    #[command(hide = true)]
    VersionApply {
        #[arg(long)]
        plan: String,
        #[arg(long)]
        no_reload: bool,
    },
    Remove {
        #[arg(required = true)]
        ids: Vec<String>,
        #[arg(long)]
        no_reload: bool,
    },
    Enable {
        id: String,
        #[arg(long)]
        no_reload: bool,
    },
    Disable {
        id: String,
        #[arg(long)]
        no_reload: bool,
    },
    Pin {
        id: String,
        #[arg(long)]
        no_reload: bool,
    },
    Unpin {
        id: String,
        #[arg(long)]
        no_reload: bool,
    },
    List,
    Outdated,
    Doctor,
    Clean {
        #[arg(long)]
        lock: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, conflicts_with_all = ["dry_run", "lock"])]
        expect_dir: Vec<PathBuf>,
    },
    History {
        /// Filter entries to those affecting a specific plugin id.
        id: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
    #[command(hide = true)]
    RestorePreview {
        #[arg(long)]
        entry: u64,
        id: String,
    },
    #[command(hide = true)]
    RestoreApply {
        #[arg(long)]
        plan: String,
        #[arg(long)]
        no_reload: bool,
    },
    Rollback {
        #[arg(long)]
        no_reload: bool,
    },
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Debug, Subcommand)]
enum ServiceAction {
    Enable { id: String },
    Disable { id: String },
    Status { id: Option<String> },
    Run { id: String },
}

fn short_rev(rev: &str) -> &str {
    if rev.len() >= 8 {
        &rev[..8]
    } else {
        rev
    }
}

fn parse_adapter_kind(s: &str) -> Result<AdapterKind, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "native" => Ok(AdapterKind::Native),
        "lua-module" => Ok(AdapterKind::LuaModule),
        "root-init" => Ok(AdapterKind::RootInit),
        "lua-file" => Ok(AdapterKind::LuaFile),
        "script" => Ok(AdapterKind::Script),
        other => Err(format!(
            "unknown adapter '{other}', expected native, lua-module, root-init, lua-file, or script"
        )),
    }
}

fn parse_init_protocol(s: &str) -> Result<InitProtocol, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "setup-options" => Ok(InitProtocol::SetupOptions),
        "setup-options-context" => Ok(InitProtocol::SetupOptionsContext),
        "setup-context-options" => Ok(InitProtocol::SetupContextOptions),
        "factory" => Ok(InitProtocol::Factory),
        "execute-only" => Ok(InitProtocol::ExecuteOnly),
        other => Err(format!(
            "unknown init protocol '{other}', expected setup-options, setup-options-context, setup-context-options, factory, or execute-only"
        )),
    }
}

fn run(cli: Cli, output: &mut Output) -> Result<ExitCode, RexipeError> {
    let preview_paths = RuntimePaths::resolve(
        cli.config.clone(),
        cli.lockfile.clone(),
        cli.data_dir.clone(),
        None,
    );
    let cfg_opt = load_user_config(&preview_paths.config_path).ok();
    let mut paths = RuntimePaths::resolve(cli.config, cli.lockfile, cli.data_dir, cfg_opt.as_ref());
    for path in [
        &mut paths.config_path,
        &mut paths.lockfile_path,
        &mut paths.data_dir,
    ] {
        if path.is_relative() {
            *path = std::path::absolute(&*path).map_err(|source| RexipeError::Io {
                path: path.clone(),
                source,
            })?;
        }
    }

    match cli.command.unwrap_or(Commands::Manager { stdio: false }) {
        Commands::Manager { stdio } => {
            if stdio {
                rexipe::manager::run_stdio(&paths)
                    .map_err(|err| RexipeError::Runtime(err.to_string()))?
            } else {
                rexipe::manager::run_terminal(&paths)
                    .map_err(|err| RexipeError::Runtime(err.to_string()))?
            }
        }
        Commands::Init { no_sync } => {
            let report = cmd_init(&paths, no_sync)?;
            if output.human(&report) {
                println!(
                    "config: {} ({})",
                    report.config_path.display(),
                    if report.config_created {
                        "created"
                    } else {
                        "existing"
                    }
                );
                let status = match report.init_lua_status {
                    InitLuaStatus::Created => "created",
                    InitLuaStatus::Updated => "updated",
                    InitLuaStatus::AlreadyConfigured => "already configured",
                    InitLuaStatus::ReadonlySkipped => "read-only, skipped",
                };
                println!("init.lua: {} ({status})", report.init_lua_path.display());
                if report.init_lua_status == InitLuaStatus::ReadonlySkipped {
                    println!("add this snippet to your Rex config:\n{}", report.snippet);
                }
                if report.synced {
                    println!("loader ready: {}", report.loader_path.display());
                }
                println!("next: rexipe add github:owner/repo");
            }
        }
        Commands::Sync {
            locked,
            no_reload,
            dry_run,
        } => {
            let report = cmd_sync_with_sink(&paths, locked, no_reload, dry_run, output)?;
            if !output.human(&report) {
                return Ok(ExitCode::SUCCESS);
            }
            if dry_run {
                for item in &report.planned {
                    println!("{}\t{}\t{}", item.id, item.action, item.detail);
                }
                println!(
                    "dry-run: {} active, {} skipped (no files modified)",
                    report.synced.len(),
                    report.skipped.len()
                );
            } else {
                println!(
                    "synced {} plugin(s), skipped {}, manifest: {}",
                    report.synced.len(),
                    report.skipped.len(),
                    report.manifest_path.display()
                );
            }
        }
        Commands::Lock => {
            let report = cmd_sync(&paths, false, true)?;
            if output.human(&report) {
                println!(
                    "locked {} plugin(s) into {}",
                    report.synced.len(),
                    paths.lockfile_path.display()
                );
            }
        }
        Commands::Update { id, no_reload } => {
            let report = cmd_update_with_sink(&paths, id.as_deref(), no_reload, output)?;
            if output.human(&report) {
                for entry in &report.updated {
                    if entry.changed {
                        println!(
                            "{}: {} -> {} ({})",
                            entry.id,
                            short_rev(&entry.old_rev),
                            short_rev(&entry.new_rev),
                            entry.resolved_version
                        );
                        for line in &entry.commits {
                            println!("  {line}");
                        }
                    } else {
                        println!("{}: up to date ({})", entry.id, short_rev(&entry.new_rev));
                    }
                    if entry.needs_build {
                        println!("  needs build: run `rexipe build {} --yes`", entry.id);
                    }
                }
                if !report.skipped_pinned.is_empty() {
                    println!("skipped pinned: {}", report.skipped_pinned.join(", "));
                }
            }
        }
        Commands::Build {
            id,
            yes,
            plan,
            expect_plan,
            force,
            no_reload,
        } => {
            if plan {
                let plan = cmd_build_plan(&paths, id.as_deref(), force)?;
                if output.human(&plan) {
                    for item in &plan.entries {
                        if item.steps.len() > 1 {
                            println!("{} at {} ({} steps):", item.id, item.rev, item.steps.len());
                            for (idx, step) in item.steps.iter().enumerate() {
                                println!("  [{}/{}] {step}", idx + 1, item.steps.len());
                            }
                        } else {
                            println!("{} at {}: {}", item.id, item.rev, item.cmd);
                        }
                        if !item.outputs.is_empty() {
                            println!("  outputs: {}", item.outputs.join(", "));
                        }
                    }
                    println!("plan: {}", plan.plan_hash);
                }
                return Ok(ExitCode::SUCCESS);
            }
            if cli.json_events && yes && expect_plan.is_none() {
                return Err(RexipeError::Config(
                    "--json-events build --yes requires --expect-plan from build --plan".into(),
                ));
            }
            let options = BuildOptions {
                target_id: id.as_deref(),
                approve: yes,
                force,
                no_reload,
                stream_output: !cli.json && !cli.json_events,
                expect_plan: expect_plan.as_deref(),
            };
            let report = cmd_build_with_sink(&paths, &options, output)?;
            if output.human(&report) {
                for entry in &report.built {
                    println!("built {} at {}", entry.id, short_rev(&entry.rev));
                }
                if !report.skipped.is_empty() {
                    println!("skipped: {}", report.skipped.join(", "));
                }
            }
        }
        Commands::Add {
            source,
            id,
            version,
            branch,
            build,
            adapter,
            recipe,
            main,
            entry,
            init,
            plan,
            yes,
            expect_plan,
            no_reload,
        } => {
            let options = AddOptions {
                id_override: id.as_deref(),
                version_raw: version.as_deref(),
                branch_raw: branch.as_deref(),
                build_raw: build.as_deref(),
                overrides: AddOverrides {
                    adapter,
                    recipe,
                    main,
                    entry,
                    init,
                },
                approve: yes,
                expect_plan: expect_plan.as_deref(),
                no_reload,
            };
            if plan {
                let add_plan = cmd_add_plan(&paths, &source, &options)?;
                if output.human(&add_plan) {
                    println!("id:      {}", add_plan.id);
                    println!("source:  {}", add_plan.source);
                    if let Some(rev) = &add_plan.revision {
                        println!("rev:     {}", short_rev(rev));
                    }
                    if let Some(a) = add_plan.adapter {
                        println!("adapter: {a}");
                    }
                    if let Some(r) = &add_plan.recipe {
                        println!("recipe:  {r}");
                    }
                    if let Some(m) = &add_plan.main {
                        println!("main:    {m}");
                    }
                    if let Some(e) = &add_plan.entry {
                        println!("entry:   {e}");
                    }
                    if let Some(i) = add_plan.init {
                        println!("init:    {i}");
                    }
                    println!("plan:    {}", add_plan.plan_hash);
                }
                return Ok(ExitCode::SUCCESS);
            }
            if cli.json_events && yes && expect_plan.is_none() {
                return Err(RexipeError::Config(
                    "--json-events add --yes requires --expect-plan from add --plan".into(),
                ));
            }
            let report = cmd_add_apply(&paths, &source, &options)?;
            if output.human(&report) {
                println!("added plugin; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::UpdatePreview { ids } => {
            let plan = preview_update(&paths, ids, output)?;
            if output.human(&plan) {
                for item in &plan.entries {
                    println!("{}: {} -> {} ({})", item.id, item.old_head, item.new_head, item.resolved_version);
                }
                for (id, reason) in &plan.skipped {
                    println!("{id}: {reason}");
                }
                println!("{}", plan.plan_hash);
            }
        }
        Commands::UpdateDiff { id, from, to } => {
            let diff = diff_update(&paths, &id, &from, &to)?;
            if output.human(&diff) {
                for line in &diff.lines {
                    println!("{line}");
                }
                if diff.truncated {
                    println!(
                        "[truncated: {} bytes, limit {} bytes / {} lines]",
                        diff.captured_bytes, diff.byte_limit, diff.line_limit
                    );
                }
            }
        }
        Commands::UpdateApply { ids, expect_plan, no_reload } => {
            let report = apply_update(&paths, ids, &expect_plan, no_reload, output)?;
            if output.human(&report) {
                for item in report.updated {
                    println!("{}: {} -> {}", item.id, item.old_rev, item.new_rev);
                }
            }
        }
        Commands::VersionPreview {
            id,
            version,
            branch,
        } => {
            let plan = preview_version(&paths, &id, version.as_deref(), branch.as_deref())?;
            if output.human(&plan) {
                println!(
                    "{}: {} -> {} ({})",
                    plan.id, plan.old_head, plan.new_head, plan.resolved_version
                );
            }
        }
        Commands::VersionApply { plan, no_reload } => {
            let parsed: VersionPlan = serde_json::from_str(&plan)
                .map_err(|err| RexipeError::Config(format!("invalid version plan: {err}")))?;
            let report = apply_version(&paths, &parsed, no_reload, output)?;
            if output.human(&report) {
                for entry in &report.updated {
                    if entry.changed {
                        println!(
                            "{}: {} -> {} ({})",
                            entry.id,
                            short_rev(&entry.old_rev),
                            short_rev(&entry.new_rev),
                            entry.resolved_version
                        );
                    } else {
                        println!("{}: up to date ({})", entry.id, short_rev(&entry.new_rev));
                    }
                    if entry.needs_build {
                        println!("  needs build: run `rexipe build {} --yes`", entry.id);
                    }
                }
            }
        }
        Commands::Remove { ids, no_reload } => {
            let report = cmd_remove_many(&paths, &ids, no_reload)?;
            if output.human(&report) {
                println!(
                    "removed '{}'; synced {} plugin(s)",
                    ids.join("', '"),
                    report.synced.len()
                );
            }
        }
        Commands::Enable { id, no_reload } => {
            let report =
                cmd_set_plugin_flag(&paths, &id, PluginBoolField::Enabled, true, no_reload)?;
            if output.human(&report) {
                println!("enabled '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::Disable { id, no_reload } => {
            let report =
                cmd_set_plugin_flag(&paths, &id, PluginBoolField::Enabled, false, no_reload)?;
            if output.human(&report) {
                println!("disabled '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::Pin { id, no_reload } => {
            let report = cmd_set_plugin_flag(&paths, &id, PluginBoolField::Pin, true, no_reload)?;
            if output.human(&report) {
                println!("pinned '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::Unpin { id, no_reload } => {
            let report = cmd_set_plugin_flag(&paths, &id, PluginBoolField::Pin, false, no_reload)?;
            if output.human(&report) {
                println!("unpinned '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::List => {
            let items = cmd_list(&paths)?;
            if output.human(&items) {
                for item in items {
                    let ver = item
                        .locked_version
                        .as_deref()
                        .or_else(|| item.locked_rev.as_deref().map(short_rev))
                        .unwrap_or("local");
                    let mut flags = Vec::new();
                    if !item.enabled {
                        flags.push("disabled");
                    }
                    if !item.installed {
                        flags.push("not-installed");
                    }
                    if item.dev {
                        flags.push("dev");
                    }
                    if item.transitive {
                        flags.push("transitive");
                    }
                    if item.pin {
                        flags.push("pinned");
                    }
                    if item.needs_build {
                        flags.push("needs-build");
                    } else if item.build_status == BuildStatus::BuiltUnverified {
                        flags.push("built-unverified");
                    } else if item.build_status == BuildStatus::ArtifactsVerified {
                        flags.push("artifacts-verified");
                    }
                    if !item.blocks.is_empty() {
                        flags.push("block");
                    }
                    if item.has_service {
                        flags.push("service");
                    }
                    let status = if flags.is_empty() {
                        "ok".to_string()
                    } else {
                        flags.join(",")
                    };
                    println!("{}\t{}\t{}\t[{}]", item.id, item.source, ver, status);
                }
            }
        }
        Commands::Outdated => {
            let items = cmd_outdated_with_sink(&paths, output)?;
            if output.human(&items) {
                let mut any_outdated = false;
                for item in &items {
                    if item.outdated {
                        any_outdated = true;
                        let cur = item
                            .current_version
                            .as_deref()
                            .or_else(|| item.current_rev.as_deref().map(short_rev))
                            .unwrap_or("unlocked");
                        let latest = item
                            .latest_version
                            .as_deref()
                            .or_else(|| item.latest_rev.as_deref().map(short_rev))
                            .unwrap_or("unknown");
                        let tag = if item.pinned { " [pinned]" } else { "" };
                        println!(
                            "{}\t{} -> {} ({} -> {}){tag}",
                            item.id,
                            cur,
                            latest,
                            item.current_rev.as_deref().map(short_rev).unwrap_or("-"),
                            item.latest_rev.as_deref().map(short_rev).unwrap_or("-"),
                        );
                        for commit in &item.commits {
                            println!("  {commit}");
                        }
                    }
                }
                if !any_outdated {
                    println!("all {} active plugin(s) are up to date", items.len());
                }
            }
        }
        Commands::Doctor => {
            let report = cmd_doctor(&paths)?;
            let failed = !report.issues.is_empty() || !report.missing_bins.is_empty();
            if failed && cli.json_events {
                output.doctor_failed(&report);
                return Ok(ExitCode::from(3));
            }
            if output.human(&report) {
                println!(
                    "config={} lockfile={} git={} rex={} issues={}",
                    report.config_exists,
                    report.lockfile_exists,
                    report.git_available,
                    report.rex_available,
                    report.issues.len()
                );
                if let Some(source) = &report.install_source {
                    println!("install_source={source}");
                }
                for issue in &report.issues {
                    eprintln!("  issue: {issue}");
                }
                if !report.missing_bins.is_empty() {
                    eprintln!("  missing bins: {}", report.missing_bins.join(", "));
                }
            }
            if failed {
                return Err(RexipeError::Drift(
                    "doctor found environment or plugin issues".to_string(),
                ));
            }
        }
        Commands::Clean {
            lock,
            dry_run,
            expect_dir,
        } => {
            let report = cmd_clean(&paths, lock, dry_run, &expect_dir)?;
            if output.human(&report) {
                println!(
                    "removed {} dir(s), pruned {} lock entry(s) (dry_run={})",
                    report.removed_dirs.len(),
                    report.pruned_lock_entries.len(),
                    report.dry_run
                );
            }
        }
        Commands::History { id, limit } => {
            let report = cmd_history(&paths, id.as_deref(), limit)?;
            if output.human(&report) {
                if let Some(warning) = &report.warning {
                    eprintln!("warning: {}", warning.message);
                }
                if report.entries.is_empty() {
                    println!("no committed history entries");
                }
                for entry in &report.entries {
                    println!(
                        "#{} {} [{}] ({} change(s))",
                        entry.id,
                        entry.operation.as_str(),
                        entry.outcome.as_str(),
                        entry.changes.len()
                    );
                    for change in &entry.changes {
                        let old_rev = change.old_rev().map(short_rev).unwrap_or("none");
                        let new_rev = change.new_rev().map(short_rev).unwrap_or("removed");
                        println!("  {}\t{} -> {}", change.id, old_rev, new_rev);
                    }
                }
            }
        }
        Commands::RestorePreview { entry, id } => {
            let plan = preview_restore(&paths, entry, &id)?;
            if output.human(&plan) {
                println!(
                    "restore {} from #{}: {} -> {} ({})",
                    plan.plugin_id,
                    plan.history_id,
                    short_rev(&plan.current_rev),
                    short_rev(&plan.target_rev),
                    plan.target_version
                );
                if let Some(edit) = &plan.declaration_edit {
                    println!(
                        "  declaration {}: {} -> {}",
                        edit.declaration.display(),
                        edit.from,
                        edit.to
                    );
                }
                if plan.needs_build {
                    println!("  needs build after restore");
                }
            }
        }
        Commands::RestoreApply { plan, no_reload } => {
            let parsed: RestorePlan = serde_json::from_str(&plan)
                .map_err(|err| RexipeError::Config(format!("invalid restore plan: {err}")))?;
            let report = apply_restore(&paths, &parsed, no_reload, output)?;
            if output.human(&report) {
                println!(
                    "restored {} from #{}: {} -> {} ({})",
                    report.plugin_id,
                    report.history_id,
                    short_rev(&report.old_rev),
                    short_rev(&report.new_rev),
                    report.resolved_version
                );
                if let Some(decl) = &report.declaration_edited {
                    println!("  declaration restored: {}", decl.display());
                }
                if report.needs_build {
                    println!(
                        "  needs build: run `rexipe build {} --yes`",
                        report.plugin_id
                    );
                }
            }
        }
        Commands::Rollback { no_reload } => {
            let report = cmd_rollback(&paths, no_reload)?;
            if output.human(&report) {
                println!(
                    "rolled back manifest={} lockfile={} checkouts={} reloaded={}",
                    report.manifest_restored,
                    report.lockfile_restored,
                    report.checkouts_restored.len(),
                    report.reloaded
                );
            }
        }
        Commands::Service { action } => match action {
            ServiceAction::Enable { id } => {
                let report = cmd_service_enable(&paths, &id)?;
                if output.human(&report) {
                    println!(
                        "enabled service '{}' ({})",
                        report.id,
                        report.unit_path.display()
                    );
                }
            }
            ServiceAction::Disable { id } => {
                let report = cmd_service_disable(&id)?;
                if !output.human(&report) {
                    return Ok(ExitCode::SUCCESS);
                }
                if report.removed_existing {
                    println!(
                        "disabled service '{}' (removed {})",
                        report.id,
                        report.unit_path.display()
                    );
                } else {
                    println!("service '{}' is not enabled", report.id);
                }
            }
            ServiceAction::Status { id } => {
                let items = cmd_service_status(&paths, id.as_deref())?;
                if output.human(&items) {
                    for item in items {
                        println!(
                            "{}\t{}\tinstalled={}\tactive={}\t{}",
                            item.id,
                            item.kind,
                            item.installed,
                            item.active,
                            item.unit_path.display()
                        );
                    }
                }
            }
            ServiceAction::Run { id } => {
                if cli.json_events {
                    return Err(RexipeError::Config(
                        "service run owns its output and cannot stream JSON events".into(),
                    ));
                }
                let code = cmd_service_run(&paths, &id)?;
                return Ok(ExitCode::from(code as u8));
            }
        },
    }

    Ok(ExitCode::from(0))
}

#[cfg(unix)]
fn manager_write(operation: &str) -> ExitCode {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    // Rex terminates the plugin's process group on reload. Keep confirmed writes alive.
    let status = std::env::current_exe().and_then(|exe| {
        Command::new(exe)
            .args(std::env::args_os().skip(2))
            .stdin(Stdio::null())
            .process_group(0)
            .status()
    });
    match status {
        Ok(status) => ExitCode::from(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u8,
        ),
        Err(err) => {
            Output::new(false, true, operation).failure(&RexipeError::Runtime(format!(
                "manager write failed: {err}"
            )));
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    use clap::CommandFactory;
    let mut args = std::env::args_os().skip(1).peekable();
    #[cfg(unix)]
    let isolated = args.next_if(|a| a == "--manager-write").is_some();
    let mut command = Cli::command().no_binary_name(true);
    let matches = command
        .try_get_matches_from_mut(args)
        .unwrap_or_else(|err| err.exit());
    let operation = matches.subcommand_name().unwrap_or("manager");
    if operation == "manager" {
        let is_stdio = matches
            .subcommand_matches("manager")
            .is_some_and(|m| m.get_flag("stdio"));
        if matches.get_flag("json") || matches.get_flag("json_events") {
            command.error(clap::error::ErrorKind::ArgumentConflict,
                "the Manager needs an interactive terminal. Use a command such as rexipe list --json for machine output").exit();
        }
        let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        if !is_stdio && !tty {
            if matches.subcommand_name().is_none() {
                let _ = command.print_help();
                return ExitCode::SUCCESS;
            }
            command
                .error(
                    clap::error::ErrorKind::InvalidValue,
                    "rexipe manager requires a terminal (or pass --stdio)",
                )
                .exit();
        }
    }
    #[cfg(unix)]
    if isolated {
        if !matches.get_flag("json_events") {
            command
                .error(
                    clap::error::ErrorKind::MissingRequiredArgument,
                    "--manager-write requires --json-events",
                )
                .exit();
        }
        return manager_write(operation);
    }
    if operation != "manager" {
        rexipe::git::install_git_signal_forwarder();
    }
    let mut output = Output::new(
        matches.get_flag("json"),
        matches.get_flag("json_events"),
        operation,
    );
    let cli =
        <Cli as clap::FromArgMatches>::from_arg_matches(&matches).unwrap_or_else(|err| err.exit());
    match run(cli, &mut output) {
        Ok(code) => code,
        Err(err) => {
            output.failure(&err);
            ExitCode::from(err.exit_code() as u8)
        }
    }
}
