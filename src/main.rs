use clap::{Parser, Subcommand};
use rexipe::commands::{
    cmd_add, cmd_build_with_options, cmd_clean, cmd_client_setup, cmd_doctor, cmd_init, cmd_list,
    cmd_outdated, cmd_remove, cmd_rollback, cmd_service_disable, cmd_service_enable,
    cmd_service_run, cmd_service_status, cmd_set_plugin_flag, cmd_sync, cmd_sync_with_options,
    cmd_update, load_user_config, InitLuaStatus, PluginBoolField, RuntimePaths,
};
use rexipe::error::RexipeError;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(name = "rexipe", version, about = "Plugin manager for Superlogical Rex")]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[arg(long, global = true)]
    lockfile: Option<PathBuf>,

    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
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
        id: Option<String>,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        no_reload: bool,
    },
    Add {
        source: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        build: Option<String>,
        #[arg(long)]
        no_reload: bool,
    },
    Remove {
        id: String,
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
    },
    Rollback {
        #[arg(long)]
        no_reload: bool,
    },
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    Client {
        #[command(subcommand)]
        action: ClientAction,
    },
}

#[derive(Debug, Subcommand)]
enum ServiceAction {
    Enable { id: String },
    Disable { id: String },
    Status { id: Option<String> },
    Run { id: String },
}

#[derive(Debug, Subcommand)]
enum ClientAction {
    Setup {
        #[arg(long = "host")]
        hosts: Vec<String>,
        #[arg(long)]
        rexipe_bin: Option<String>,
        #[arg(long)]
        install_dir: Option<PathBuf>,
        #[arg(long)]
        include_local: bool,
        #[arg(long)]
        write_init: bool,
    },
}

fn short_rev(rev: &str) -> &str {
    if rev.len() >= 8 {
        &rev[..8]
    } else {
        rev
    }
}

fn run(cli: Cli) -> Result<ExitCode, RexipeError> {
    let preview_paths = RuntimePaths::resolve(
        cli.config.clone(),
        cli.lockfile.clone(),
        cli.data_dir.clone(),
        None,
    );
    let cfg_opt = load_user_config(&preview_paths.config_path).ok();
    let paths = RuntimePaths::resolve(cli.config, cli.lockfile, cli.data_dir, cfg_opt.as_ref());

    match cli.command {
        Commands::Init { no_sync } => {
            let report = cmd_init(&paths, no_sync)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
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
            let report = cmd_sync_with_options(&paths, locked, no_reload, dry_run)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else if dry_run {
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
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!(
                    "locked {} plugin(s) into {}",
                    report.synced.len(),
                    paths.lockfile_path.display()
                );
            }
        }
        Commands::Update { id, no_reload } => {
            let report = cmd_update(&paths, id.as_deref(), no_reload)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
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
            force,
            no_reload,
        } => {
            let report =
                cmd_build_with_options(&paths, id.as_deref(), yes, force, no_reload, !cli.json)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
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
            build,
            no_reload,
        } => {
            let report = cmd_add(
                &paths,
                &source,
                id.as_deref(),
                version.as_deref(),
                build.as_deref(),
                no_reload,
            )?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("added plugin; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::Remove { id, no_reload } => {
            let report = cmd_remove(&paths, &id, no_reload)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("removed '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::Enable { id, no_reload } => {
            let report = cmd_set_plugin_flag(&paths, &id, PluginBoolField::Enabled, true, no_reload)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("enabled '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::Disable { id, no_reload } => {
            let report = cmd_set_plugin_flag(&paths, &id, PluginBoolField::Enabled, false, no_reload)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("disabled '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::Pin { id, no_reload } => {
            let report = cmd_set_plugin_flag(&paths, &id, PluginBoolField::Pin, true, no_reload)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("pinned '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::Unpin { id, no_reload } => {
            let report = cmd_set_plugin_flag(&paths, &id, PluginBoolField::Pin, false, no_reload)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("unpinned '{id}'; synced {} plugin(s)", report.synced.len());
            }
        }
        Commands::List => {
            let items = cmd_list(&paths)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&items).unwrap_or_default()
                );
            } else {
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
            let items = cmd_outdated(&paths)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&items).unwrap_or_default()
                );
            } else {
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
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!(
                    "config={} lockfile={} git={} rex={} issues={}",
                    report.config_exists,
                    report.lockfile_exists,
                    report.git_available,
                    report.rex_available,
                    report.issues.len()
                );
                for issue in &report.issues {
                    eprintln!("  issue: {issue}");
                }
                if !report.missing_bins.is_empty() {
                    eprintln!("  missing bins: {}", report.missing_bins.join(", "));
                }
            }
            if !report.issues.is_empty() || !report.missing_bins.is_empty() {
                return Err(RexipeError::Drift(
                    "doctor found environment or plugin issues".to_string(),
                ));
            }
        }
        Commands::Clean { lock, dry_run } => {
            let report = cmd_clean(&paths, lock, dry_run)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!(
                    "removed {} dir(s), pruned {} lock entry(s) (dry_run={})",
                    report.removed_dirs.len(),
                    report.pruned_lock_entries.len(),
                    report.dry_run
                );
            }
        }
        Commands::Rollback { no_reload } => {
            let report = cmd_rollback(&paths, no_reload)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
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
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                } else {
                    println!("enabled service '{}' ({})", report.id, report.unit_path.display());
                }
            }
            ServiceAction::Disable { id } => {
                let report = cmd_service_disable(&id)?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                } else if report.removed_existing {
                    println!("disabled service '{}' (removed {})", report.id, report.unit_path.display());
                } else {
                    println!("service '{}' is not enabled", report.id);
                }
            }
            ServiceAction::Status { id } => {
                let items = cmd_service_status(&paths, id.as_deref())?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&items).unwrap_or_default()
                    );
                } else {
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
                let code = cmd_service_run(&paths, &id)?;
                return Ok(ExitCode::from(code as u8));
            }
        },
        Commands::Client { action } => match action {
            ClientAction::Setup {
                hosts,
                rexipe_bin,
                install_dir,
                include_local,
                write_init,
            } => {
                let report = cmd_client_setup(
                    &paths,
                    &hosts,
                    rexipe_bin.as_deref(),
                    install_dir.as_deref(),
                    include_local,
                    write_init,
                )?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                } else {
                    println!("installed ui.lua: {}", report.ui_path.display());
                    println!("discovered {} host(s):", report.hosts.len());
                    for h in &report.hosts {
                        println!(
                            "  {}\t{}\t{}{}",
                            h.host_label,
                            h.host_id,
                            h.rexipe_bin,
                            if h.local_exec { " (local)" } else { "" }
                        );
                    }
                    match report.init_lua_status {
                        Some(InitLuaStatus::Created) => {
                            println!("init.lua: {} (created)", report.init_lua_path.display());
                        }
                        Some(InitLuaStatus::Updated) => {
                            println!("init.lua: {} (updated)", report.init_lua_path.display());
                        }
                        Some(InitLuaStatus::AlreadyConfigured) => {
                            println!(
                                "init.lua: {} (already configured)",
                                report.init_lua_path.display()
                            );
                        }
                        Some(InitLuaStatus::ReadonlySkipped) => {
                            println!(
                                "init.lua: {} (read-only, skipped)\nadd this snippet:\n{}",
                                report.init_lua_path.display(),
                                report.snippet
                            );
                        }
                        None => {
                            println!(
                                "add this snippet to {} (or re-run with --write-init):\n{}",
                                report.init_lua_path.display(),
                                report.snippet
                            );
                        }
                    }
                }
            }
        },
    }

    Ok(ExitCode::from(0))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(err.exit_code() as u8)
        }
    }
}
