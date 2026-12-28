use rexipe::commands::{
    BuildPlan, BuildPlanItem, HistoryReport, OutdatedEntry, PluginListItem, RestorePlan,
    RestoreReport,
};
use rexipe::model::history::{
    HistoryEntry, HistoryOperation, HistoryOutcome, HistoryPluginChange,
};
use rexipe::model::ir::AdapterKind;
use rexipe::model::lockfile::LockedPlugin;
use rexipe::model::source::{PluginId, PluginSource, VersionTarget};
use rexipe::manager::state::{
    Effect, FilterKind, JobEvent, JobFailure, JobOutcome, JobRequest, ManagerState, PersistedState,
    Viewport,
};
use rexipe::manager::view::{
    display_width, parse_ansi_spans, truncate_cells, Node, StyledSpan, Tone,
};
use rexipe::progress::ProgressEvent;
use std::path::PathBuf;
use std::str::FromStr;

fn sample_plugin(id: &str, needs_build: bool, enabled: bool, pin: bool) -> PluginListItem {
    PluginListItem {
        id: id.into(),
        source: format!("github:example/{id}"),
        enabled,
        pin,
        dev: false,
        transitive: false,
        editable: true,
        version: Some("^1.0.0".into()),
        branch: None,
        locked_version: Some("v1.2.3".into()),
        locked_rev: Some("abcdef1234567890".into()),
        adapter: Some("native".into()),
        installed: true,
        needs_build,
        build_cmd: needs_build.then(|| "sh build.sh".into()),
        blocks: vec![format!("com.example.{id}")],
        has_service: false,
        daemon: None,
        plugin_dir: PathBuf::from(format!("/tmp/plugins/{id}")),
        deps: Vec::new(),
    }
}

#[test]
fn responsive_wide_vs_narrow_layout_and_details() {
    let mut state = ManagerState::new(false, false);
    let eff = state.init(
        Viewport {
            width: 120,
            height: 24,
        },
        None,
    );
    let job_id = match eff.first() {
        Some(Effect::StartQuery(id, JobRequest::List)) => *id,
        other => panic!("expected initial List query, got {other:?}"),
    };
    state.on_job_event(JobEvent::Finished {
        job_id,
        result: Ok(JobOutcome::List(vec![
            sample_plugin("alpha", false, true, false),
            sample_plugin("beta", true, true, false),
        ])),
    });

    // Wide viewport renders Split(Table, KvList("Details   alpha"))
    let wide = state.render_view();
    match wide {
        Node::Page { body, .. } => match *body {
            Node::Split { left, right, .. } => {
                assert!(matches!(*left, Node::Table { .. }));
                match *right {
                    Node::KvList { title, .. } => assert_eq!(title, "Details   alpha"),
                    other => panic!("expected KvList details, got {other:?}"),
                }
            }
            other => panic!("expected Split on wide viewport, got {other:?}"),
        },
        other => panic!("expected Page root, got {other:?}"),
    }

    // Move selection to beta and shrink viewport below 100 cols
    state.handle_key("j", None);
    assert_eq!(state.selected_id.as_deref(), Some("beta"));
    state.resize(72, 16);
    match state.render_view() {
        Node::Page { body, .. } => assert!(matches!(*body, Node::Table { .. })),
        other => panic!("expected Page(Table) on narrow viewport, got {other:?}"),
    }

    // Enter opens Details overlay, Esc returns to list
    state.handle_key("enter", None);
    match state.render_view() {
        Node::Page { body, .. } => match *body {
            Node::KvList { title, .. } => assert_eq!(title, "Details   beta"),
            other => panic!("expected Details KvList, got {other:?}"),
        },
        other => panic!("expected Page, got {other:?}"),
    }
    state.handle_key("esc", None);
    match state.render_view() {
        Node::Page { body, .. } => assert!(matches!(*body, Node::Table { .. })),
        other => panic!("expected Table after Esc, got {other:?}"),
    }
}

#[test]
fn actions_from_details_explain_unavailable_updates_and_confirm_disable() {
    let mut state = ManagerState::new(false, false);
    state.resize(40, 9);
    let mut local = sample_plugin("local", false, true, false);
    local.source = "path:/tmp/local".into();
    state.plugins = vec![local, sample_plugin("remote", false, true, true)];

    state.handle_key("enter", None);
    state.handle_key("?", None);
    state.handle_key("down", None);
    let Node::Page { footer, hints, .. } = state.render_view() else {
        panic!("missing action menu");
    };
    assert_eq!(footer, "Local directory");
    assert!(hints.iter().all(|hint| hint.key != "Enter"));
    assert!(state.handle_key("enter", None).is_empty());
    state.handle_key("esc", None);
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Local directory");
    state.handle_key("?", None);
    state.handle_key("enter", None);
    assert!(matches!(
        state.handle_key("y", None).as_slice(),
        [Effect::StartWrite(_, JobRequest::SetEnabled { id, enabled: false })] if id == "local"
    ));
}

#[test]
fn actions_share_readonly_and_update_eligibility_with_shortcuts() {
    let mut state = ManagerState::new(false, false);
    let mut dependency = sample_plugin("dependency", false, true, true);
    dependency.transitive = true;
    dependency.editable = false;
    state.plugins.push(dependency);
    assert!(state.handle_key("e", None).is_empty());
    assert_eq!(state.status, "Dependency only");
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Pinned revision");
    assert!(state.handle_key("U", None).is_empty());
    assert_eq!(state.status, "No eligible plugins");

    state
        .plugins
        .push(sample_plugin("remote", false, true, false));
    state.lockfile_readonly = true;
    assert!(state.handle_key("U", None).is_empty());
    assert_eq!(state.status, "Read-only lockfile");
    state.lockfile_readonly = false;
    state.handle_key("?", None);
    state.handle_key("down", None);
    state.handle_key("down", None);
    state.handle_key("enter", None);
    assert!(matches!(
        state.handle_key("y", None).as_slice(),
        [Effect::StartWrite(
            _,
            JobRequest::Update { target_id: None }
        )]
    ));
}

#[test]
fn query_job_does_not_block_browsing_or_filtering() {
    let mut state = ManagerState::new(false, false);
    let eff = state.init(
        Viewport {
            width: 120,
            height: 24,
        },
        None,
    );
    let list_id = match eff[0] {
        Effect::StartQuery(id, _) => id,
        _ => panic!("expected list query"),
    };
    state.on_job_event(JobEvent::Finished {
        job_id: list_id,
        result: Ok(JobOutcome::List(vec![
            sample_plugin("alpha", false, true, false),
            sample_plugin("beta", false, true, true),
        ])),
    });

    // Start outdated query
    let out_eff = state.handle_key("o", None);
    let out_id = match out_eff.first() {
        Some(Effect::StartQuery(id, JobRequest::Outdated)) => *id,
        other => panic!("expected StartQuery(Outdated), got {other:?}"),
    };
    assert!(state.query_job.is_some());

    // While outdated is still running, navigation & filter remain fully responsive
    state.handle_key("j", None);
    assert_eq!(state.selected_id.as_deref(), Some("beta"));

    state.handle_key("f", None);
    assert_eq!(state.filter, FilterKind::NeedsBuild);

    // Cancel running query with `c`
    let cancel_eff = state.handle_key("c", None);
    assert_eq!(cancel_eff, vec![Effect::CancelQuery(out_id)]);
    assert!(state.query_job.is_some());
    state.on_job_event(JobEvent::Finished {
        job_id: out_id,
        result: Err(JobFailure::Cancelled),
    });
    assert_eq!(state.status, "Cancelled");
}

#[test]
fn build_log_follow_pause_new_counter_and_ansi_parsing() {
    let mut state = ManagerState::new(false, false);
    let effects = state.init(
        Viewport {
            width: 120,
            height: 14,
        },
        None,
    );
    let Effect::StartQuery(id, _) = effects[0] else {
        panic!("missing list query")
    };
    state.on_job_event(JobEvent::Finished {
        job_id: id,
        result: Ok(JobOutcome::List(vec![sample_plugin(
            "beta", true, true, false,
        )])),
    });

    // Simulate BuildPlan response -> opens Build review confirm
    let plan_eff = state.handle_key("b", None);
    let plan_id = match plan_eff.iter().find_map(|e| match e {
        Effect::StartQuery(id, JobRequest::BuildPlan { .. }) => Some(*id),
        _ => None,
    }) {
        Some(id) => id,
        None => panic!("expected BuildPlan query"),
    };
    state.on_job_event(JobEvent::Finished {
        job_id: plan_id,
        result: Ok(JobOutcome::BuildPlan(BuildPlan {
            target: Some("beta".into()),
            force: false,
            plan_hash: "sha256:deadbeef".into(),
            entries: vec![BuildPlanItem {
                id: "beta".into(),
                rev: "abcdef12".into(),
                cmd: "sh staged.sh".into(),
                source: "git:/tmp/raw".into(),
                cwd: PathBuf::from("/tmp/store/beta"),
                data_dir: PathBuf::from("/tmp/data/beta"),
                requires_approval: true,
            }],
            skipped: Vec::new(),
        })),
    });

    // Confirm with `y` -> starts Build write job and switches to Build log
    let build_eff = state.handle_key("y", None);
    let build_id = match build_eff.first() {
        Some(Effect::StartWrite(id, JobRequest::Build { .. })) => *id,
        other => panic!("expected StartWrite(Build), got {other:?}"),
    };

    for i in 0..20 {
        state.on_job_event(JobEvent::Progress {
            job_id: build_id,
            event: ProgressEvent::OutputLine {
                id: "beta".into(),
                stream: "stdout".into(),
                line: format!("\x1b[32mline-{i}\x1b[0m"),
            },
        });
    }

    // Pause follow with `k`
    state.handle_key("k", None);
    assert!(!state.log.follow);
    let paused_scroll = state.log.scroll;

    // Emit new stderr line while paused -> scroll stays fixed, paused_new increments
    state.on_job_event(JobEvent::Progress {
        job_id: build_id,
        event: ProgressEvent::OutputLine {
            id: "beta".into(),
            stream: "stderr".into(),
            line: "warning-one".into(),
        },
    });
    assert_eq!(state.log.scroll, paused_scroll);
    assert_eq!(state.log.paused_new, 1);

    // Resume follow with `shift+g`
    state.handle_key("shift+g", None);
    assert!(state.log.follow);
    assert_eq!(state.log.paused_new, 0);

    // Verify ANSI parsing stripped escape codes into Tone::Ok
    let spans = parse_ansi_spans("\x1b[32mgreen\x1b[0m plain", Tone::Default);
    assert_eq!(
        spans,
        vec![
            StyledSpan::styled("green", Tone::Ok),
            StyledSpan::styled(" plain", Tone::Default),
        ]
    );
}

#[test]
fn approval_requires_contiguous_wrapped_pages_and_resets_on_resize() {
    let mut state = ManagerState::new(false, false);
    state.resize(32, 8);
    let effects = state.handle_key("B", None);
    let Effect::StartQuery(job_id, _) = effects[0] else {
        panic!("missing build plan")
    };
    let command = format!(
        "printf '%s' '{}' && printf reviewed-tail",
        "构建".repeat(35)
    );
    state.on_job_event(JobEvent::Finished {
        job_id,
        result: Ok(JobOutcome::BuildPlan(BuildPlan {
            target: None,
            force: false,
            plan_hash: "fixture".into(),
            skipped: Vec::new(),
            entries: vec![BuildPlanItem {
                id: "example".into(),
                rev: "abcdef1234567890".into(),
                cmd: command.clone(),
                source: "github:example/example".into(),
                cwd: "/tmp/plugin".into(),
                data_dir: "/tmp/data".into(),
                requires_approval: true,
            }],
        })),
    });
    assert!(state.handle_key("y", None).is_empty());
    state.handle_key("end", None);
    assert!(state.handle_key("y", None).is_empty());
    let page = |state: &ManagerState| {
        let Node::Page { body, hints, .. } = state.render_view() else {
            panic!("missing page")
        };
        let Node::Confirm { lines, .. } = *body else {
            panic!("missing confirmation")
        };
        (lines, hints.iter().any(|hint| hint.key == "y"))
    };
    let (first, _) = page(&state);
    let mut seen = first.concat();
    let mut approved = false;
    for _ in 0..32 {
        state.handle_key("j", None);
        let (rows, ready) = page(&state);
        assert!(rows.iter().all(|line| display_width(line) <= 30));
        seen.push_str(rows.last().unwrap());
        if ready {
            approved = true;
            break;
        }
    }
    assert!(approved && seen.contains(&command), "{seen}");
    state.resize(30, 8);
    assert!(state.handle_key("y", None).is_empty());
    for _ in 0..32 {
        if page(&state).1 {
            break;
        }
        state.handle_key("pgdn", None);
    }
    assert!(
        matches!(state.handle_key("y", None).as_slice(), [Effect::StartWrite(_, JobRequest::Build { plan_hash, .. })] if plan_hash == "fixture")
    );
}

#[test]
fn readonly_sync_and_daemon_columns_keep_distinct_meanings() {
    use rexipe::commands::{DaemonOwner, DaemonState, DaemonStatus};
    let mut state = ManagerState::new(true, true);
    let effects = state.init(
        Viewport {
            width: 120,
            height: 24,
        },
        None,
    );
    let Effect::StartQuery(job_id, _) = effects[0] else {
        panic!("missing list query")
    };
    let mut p = sample_plugin("rexume", false, true, false);
    p.daemon = Some(DaemonStatus {
        owner: DaemonOwner::External,
        state: DaemonState::Running,
    });
    state.on_job_event(JobEvent::Finished {
        job_id,
        result: Ok(JobOutcome::List(vec![p])),
    });
    let Node::Page { body, .. } = state.render_view() else {
        panic!("missing page")
    };
    let Node::Split { left, right, .. } = *body else {
        panic!("missing wide layout")
    };
    let Node::Table { headers, rows, .. } = *left else {
        panic!("missing table")
    };
    assert!(headers.contains("DAEMON"));
    assert_eq!(rows[0].cells[1].text.trim(), "installed");
    assert_eq!(rows[0].cells[2].text.trim(), "running");
    let Node::KvList { lines, .. } = *right else {
        panic!("missing details")
    };
    assert!(lines.iter().any(|row| row
        .spans
        .iter()
        .any(|span| span.text == "running (external)")));
    assert!(state.handle_key("E", None).is_empty());
    state.handle_key("s", None);
    assert!(matches!(
        state.handle_key("y", None).as_slice(),
        [Effect::StartWrite(_, JobRequest::Sync { locked: true })]
    ));
}
#[test]
fn unicode_width_and_persisted_state_roundtrip() {
    assert_eq!(display_width("插件管理"), 8);
    assert_eq!(truncate_cells("插件管理工具", 5), "插件…");

    let mut state = ManagerState::new(false, false);
    state.init(
        Viewport {
            width: 100,
            height: 24,
        },
        Some(PersistedState {
            filter: FilterKind::Pinned,
            query: "beta".into(),
            selected: Some("beta".into()),
        }),
    );
    assert_eq!(state.filter, FilterKind::Pinned);
    assert_eq!(state.query, "beta");
    assert_eq!(state.selected_id.as_deref(), Some("beta"));

    // Verify OutdatedEntry integration
    state.outdated.insert(
        "beta".into(),
        OutdatedEntry {
            id: "beta".into(),
            source: "github:example/beta".into(),
            current_version: Some("v1.0.0".into()),
            current_rev: Some("11111111".into()),
            latest_version: Some("v1.1.0".into()),
            latest_rev: Some("22222222".into()),
            outdated: true,
            pinned: false,
            dev: false,
            transitive: false,
            commits: vec!["feat: update".into()],
        },
    );
    assert_eq!(
        serde_json::to_value(state.persisted_state()).unwrap()["filter"],
        "pinned"
    );
    assert_eq!(parse_ansi_spans("\x1bé正常", Tone::Default)[0].text, "正常");
}

#[test]
fn history_view_details_and_targeted_restore_confirm_flow() {
    let mut state = ManagerState::new(false, false);
    state.resize(120, 24);

    let eff = state.handle_key("H", None);
    let hist_job = match eff.as_slice() {
        [Effect::StartQuery(id, JobRequest::History)] => *id,
        other => panic!("expected History query, got {other:?}"),
    };

    let old_lock = LockedPlugin {
        id: PluginId::new("alpha").unwrap(),
        source: PluginSource::from_str("github:example/alpha").unwrap(),
        subdir: String::new(),
        adapter: AdapterKind::Raw,
        resolved_version: "1.0.0".into(),
        rev: "1111111111111111111111111111111111111111".into(),
        tree_hash: "sha256:aaa".into(),
        build_cmd_hash: String::new(),
        built_rev: "1111111111111111111111111111111111111111".into(),
        release_assets: Default::default(),
        target: Some(VersionTarget::Default),
    };
    let mut new_lock = old_lock.clone();
    new_lock.resolved_version = "2.0.0".into();
    new_lock.rev = "2222222222222222222222222222222222222222".into();

    state.on_job_event(JobEvent::Finished {
        job_id: hist_job,
        result: Ok(JobOutcome::History(HistoryReport {
            path: PathBuf::from("/tmp/data/history.json"),
            limit: 200,
            entries: vec![HistoryEntry {
                id: 7,
                timestamp_unix: 1700000000,
                operation: HistoryOperation::Update,
                outcome: HistoryOutcome::Committed,
                detail: Some("update all".into()),
                reloaded: true,
                changes: vec![HistoryPluginChange {
                    id: PluginId::new("alpha").unwrap(),
                    old_lock: Some(old_lock.clone()),
                    new_lock: Some(new_lock),
                    declaration_change: None,
                    needs_build: false,
                }],
            }],
            warning: None,
        })),
    });

    // Wide screen shows Split(Table, KvList("History   #7 alpha"))
    let Node::Page { body, .. } = state.render_view() else {
        panic!("expected Page")
    };
    let Node::Split { left, right, .. } = *body else {
        panic!("expected Split in wide History view")
    };
    assert!(matches!(*left, Node::Table { .. }));
    match *right {
        Node::KvList { title, .. } => assert_eq!(title, "History   #7 alpha"),
        other => panic!("expected history details KvList, got {other:?}"),
    }

    // Press R to preview restore -> dispatches read-only PreviewRestore query
    let preview_eff = state.handle_key("R", None);
    let preview_job = match preview_eff.as_slice() {
        [Effect::StartQuery(id, JobRequest::PreviewRestore { history_id: 7, plugin_id })]
            if plugin_id == "alpha" =>
        {
            *id
        }
        other => panic!("expected PreviewRestore query, got {other:?}"),
    };

    let plan = RestorePlan {
        history_id: 7,
        plugin_id: PluginId::new("alpha").unwrap(),
        source: "github:example/alpha".into(),
        current_rev: "2222222222222222222222222222222222222222".into(),
        current_version: "2.0.0".into(),
        target_rev: "1111111111111111111111111111111111111111".into(),
        target_version: "1.0.0".into(),
        target_lock: old_lock,
        declaration_edit: None,
        needs_build: false,
        affected_plugins: vec!["alpha".into()],
        notes: vec!["No other installed plugins will be moved or installed.".into()],
    };
    state.on_job_event(JobEvent::Finished {
        job_id: preview_job,
        result: Ok(JobOutcome::RestorePreview(Box::new(plan))),
    });

    // Confirm with y -> dispatches ApplyRestore write job
    let apply_eff = state.handle_key("y", None);
    let apply_job = match apply_eff.as_slice() {
        [Effect::StartWrite(id, JobRequest::ApplyRestore { plan })]
            if plan.plugin_id.as_str() == "alpha" && plan.history_id == 7 =>
        {
            *id
        }
        other => panic!("expected StartWrite(ApplyRestore), got {other:?}"),
    };

    // Finishing restore refreshes plugin list and reports restored revision
    let follow = state.on_job_event(JobEvent::Finished {
        job_id: apply_job,
        result: Ok(JobOutcome::Restored(RestoreReport {
            history_id: 7,
            plugin_id: "alpha".into(),
            old_rev: "2222222222222222222222222222222222222222".into(),
            new_rev: "1111111111111111111111111111111111111111".into(),
            resolved_version: "1.0.0".into(),
            declaration_edited: None,
            needs_build: false,
            reloaded: true,
        })),
    });
    assert!(matches!(
        follow.as_slice(),
        [Effect::StartQuery(_, JobRequest::List)]
    ));
    assert!(state.status.contains("restored alpha to 11111111"));
}
