use rexipe::commands::{
    BuildEntry, BuildPlan, BuildPlanItem, BuildReport, HistoryReport, OutdatedEntry, PluginListItem,
    RestorePlan, RestoreReport, SyncReport, UpdateEntry, UpdateReport,
};
use rexipe::manager::inspection::{RuntimeObservability, TimingSource, UpdateCheckRecord};
use rexipe::manager::runtime::{BindingConflict, LoadState, RuntimeInfo, ServerMeta, Snapshot};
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
        build_status: if needs_build {
            rexipe::build_state::BuildStatus::PendingBuild
        } else {
            rexipe::build_state::BuildStatus::NotRequired
        },
        missing_build_outputs: Vec::new(),
        build_cmd: needs_build.then(|| "sh build.sh".into()),
        build_steps: Vec::new(),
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
    assert!(matches!(
        state.handle_key("enter", None).as_slice(),
        [Effect::StartQuery(_, JobRequest::PreviewUpdate { ids })] if ids.is_empty()
    ));
}

#[test]
fn marked_update_requires_reading_the_full_preview_before_apply() {
    let mut state = ManagerState::new(false, false);
    state.resize(36, 9);
    state.plugins = vec![
        sample_plugin("alpha", false, true, false),
        sample_plugin("beta", false, true, true),
        sample_plugin("gamma", false, true, false),
    ];
    state.handle_key("space", None);
    state.handle_key("down", None);
    state.handle_key("space", None);
    state.handle_key("down", None);
    let effects = state.handle_key("u", None);
    let [Effect::StartQuery(job_id, JobRequest::PreviewUpdate { ids })] = effects.as_slice() else {
        panic!("missing update preview")
    };
    assert_eq!(ids, &["alpha", "beta"]);
    let plan = serde_json::from_value(serde_json::json!({
        "ids": ids, "plan_hash": "approved", "skipped": {"beta":"pinned"},
        "entries": [{
            "id":"alpha", "source":"github:example/alpha", "target":"branch:main",
            "old_head":"a".repeat(40), "new_head":"b".repeat(40), "resolved_version":"main",
            "old_lock":{"id":"alpha", "source":"github:example/alpha", "adapter":"lua-file", "rev":"a".repeat(40), "tree_hash":"tree"},
            "non_fast_forward":true, "commits":["abc change"], "stat":"2 files changed"
        }]
    })).unwrap();
    state.on_job_event(JobEvent::Finished { job_id: *job_id, result: Ok(JobOutcome::UpdatePreview(plan)) });
    assert!(state.handle_key("y", None).is_empty());
    let mut text = String::new();
    for _ in 0..10 {
        let Node::Page { body, hints, .. } = state.render_view() else { panic!("missing page") };
        let Node::Confirm { lines, .. } = *body else { panic!("missing update confirmation") };
        text.push_str(&lines.concat());
        if hints.iter().any(|hint| hint.key == "y") { break; }
        state.handle_key("pgdn", None);
    }
    assert!(text.contains("Non-fast-forward") && text.contains("2 files changed") && text.contains("Skip beta: pinned"), "{text}");
    assert!(matches!(state.handle_key("y", None).as_slice(), [Effect::StartWrite(_, JobRequest::ApplyUpdate { ids: scope, plan_hash })] if scope == ids && plan_hash == "approved"));
}

#[test]
fn update_unavailable_reasons_and_outdated_review_prompt_are_distinct() {
    let mut state = ManagerState::new(false, false);
    state.resize(120, 24);
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Select a plugin");

    state.plugins = vec![sample_plugin("alpha", false, true, false)];
    state.plugins[0].dev = true;
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Dev override");

    state.plugins[0].dev = false;
    state.plugins[0].source = "path:/tmp/local".into();
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Local directory");

    state.plugins[0].source = "github:example/alpha".into();
    state.plugins[0].enabled = false;
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Plugin is disabled");

    state.plugins[0].enabled = true;
    state.plugins[0].pin = true;
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Pinned revision");

    state.plugins[0].pin = false;
    state.plugins[0].installed = false;
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Missing checkout");

    state.plugins[0].installed = true;
    state.plugins[0].locked_rev = None;
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "Missing lock entry");

    state.plugins[0].locked_rev = Some("abcdef1234567890".into());
    state.plugins.push(sample_plugin("beta", false, true, true));
    state.selected_id = Some("beta".into());
    state.handle_key("space", None);
    assert!(state.handle_key("u", None).is_empty());
    assert_eq!(state.status, "No eligible marked plugins");

    state.selected_id = Some("alpha".into());
    state.handle_key("space", None);
    let effects = state.handle_key("o", None);
    let [Effect::StartQuery(outdated_job, JobRequest::Outdated)] = effects.as_slice() else {
        panic!("missing outdated query");
    };
    state.on_job_event(JobEvent::Finished {
        job_id: *outdated_job,
        result: Ok(JobOutcome::Outdated(vec![OutdatedEntry {
            id: "alpha".into(),
            source: "github:example/alpha".into(),
            current_version: Some("v1.0.0".into()),
            current_rev: Some("11111111".into()),
            latest_version: Some("v1.1.0".into()),
            latest_rev: Some("22222222".into()),
            outdated: true,
            pinned: false,
            dev: false,
            transitive: false,
            commits: vec!["feat: update".into()],
        }])),
    });
    assert!(state.status.contains("u Review selected") && state.status.contains("U Review all"));

    let preview_effects = state.handle_key("u", None);
    let [Effect::StartQuery(preview_job, JobRequest::PreviewUpdate { ids })] = preview_effects.as_slice() else {
        panic!("missing preview query");
    };
    assert_eq!(ids, &["alpha", "beta"]);
    let cancel_effects = state.handle_key("c", None);
    assert_eq!(cancel_effects, vec![Effect::CancelQuery(*preview_job)]);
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
                steps: Vec::new(),
                source: "git:/tmp/raw".into(),
                cwd: PathBuf::from("/tmp/store/beta"),
                data_dir: PathBuf::from("/tmp/data/beta"),
                outputs: Vec::new(),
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
                steps: Vec::new(),
                source: "github:example/example".into(),
                cwd: "/tmp/plugin".into(),
                data_dir: "/tmp/data".into(),
                outputs: Vec::new(),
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
    assert!(headers.contains("DAEMON") && headers.contains("RUNTIME"));
    assert_eq!(rows[0].cells[1].text.trim(), "installed");
    assert_eq!(rows[0].cells[2].text.trim(), "running");
    assert_eq!(rows[0].cells[3].text.trim(), "Checking…");
    let Effect::ReadRuntime(rt_id) = state
        .on_job_event(JobEvent::Runtime(2, Snapshot::Unknown))
        .pop()
        .unwrap_or(Effect::ReadRuntime(2))
    else {
        panic!("unexpected effect")
    };
    let _ = rt_id;
    let Node::Page { body, .. } = state.render_view() else {
        panic!("missing page")
    };
    let Node::Split { left, .. } = *body else {
        panic!("missing wide layout")
    };
    let Node::Table { rows, .. } = *left else {
        panic!("missing table")
    };
    assert_eq!(rows[0].cells[3].text.trim(), "Unknown");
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
            build_review: None,
        }),
    );
    assert_eq!(state.filter, FilterKind::Pinned);
    assert_eq!(state.query, "beta");
    assert_eq!(state.selected_id.as_deref(), Some("beta"));

    // Async runtime arrives independently and separates checkout, runtime, and daemon states.
    let mut rt_state = ManagerState::new(false, false);
    let init = rt_state.init(
        Viewport {
            width: 120,
            height: 24,
        },
        None,
    );
    let Effect::StartQuery(list_id, JobRequest::List) = init[0] else {
        panic!("expected initial List query")
    };
    let after_list = rt_state.on_job_event(JobEvent::Finished {
        job_id: list_id,
        result: Ok(JobOutcome::List(vec![
            sample_plugin("alpha", false, true, false),
            sample_plugin("beta", true, true, false),
        ])),
    });
    let runtime_id = match after_list.as_slice() {
        [Effect::PersistState(_), Effect::ReadRuntime(id)] => *id,
        other => panic!("expected runtime query after list, got {other:?}"),
    };
    assert!(rt_state.query_job.is_none());
    let detail_lines = |state: &ManagerState| -> Vec<String> {
        let Node::Page { body, .. } = state.render_view() else {
            panic!("missing page")
        };
        let Node::Split { right, .. } = *body else {
            panic!("missing split")
        };
        let Node::KvList { lines, .. } = *right else {
            panic!("missing details")
        };
        lines
            .into_iter()
            .map(|line| line.spans.into_iter().map(|s| s.text).collect())
            .collect()
    };
    assert!(detail_lines(&rt_state)
        .iter()
        .any(|l| l.contains("Runtime") && l.contains("Checking…")));

    rt_state.on_job_event(JobEvent::Runtime(
        runtime_id,
        Snapshot::Current {
            plugins: std::collections::BTreeMap::from([(
                "alpha".into(),
                RuntimeInfo {
                    state: LoadState::Failed,
                    error: Some("setup boom".into()),
                    binding_conflicts: vec![BindingConflict {
                        key: "ctrl+alt+g".into(),
                        existing_key: Some("ctrl+alt+g".into()),
                        mode: None,
                        owner: Some("other".into()),
                        source: None,
                        action: Some("pane.balance".into()),
                    }],
                    load_phase: Some("setup".into()),
                    load_ms: Some(15.2),
                    timing_source: Some(TimingSource::RexMonotonic),
                    actions: vec!["boom_test".into()],
                },
            )]),
            server: ServerMeta {
                endpoint: Some("unix:///tmp/test.sock".into()),
                instance_id: Some("inst-1".into()),
                config_generation: Some(2),
                config_hash: Some("hash-1".into()),
            },
        },
    ));
    let lines = detail_lines(&rt_state);
    assert!(lines
        .iter()
        .any(|l| l.contains("Status") && l.contains("installed")));
    assert!(lines
        .iter()
        .any(|l| l.contains("Runtime") && l.contains("Failed")));
    assert!(lines
        .iter()
        .any(|l| l.contains("Error") && l.contains("setup boom")));
    assert!(lines
        .iter()
        .any(|l| l.contains("Conflict") && l.contains("ctrl+alt+g") && l.contains("other")));
    assert!(lines
        .iter()
        .any(|l| l.contains("Load phase") && l.contains("setup")));
    assert!(lines
        .iter()
        .any(|l| l.contains("Load time") && l.contains("15 ms (monotonic)")));
    assert!(lines
        .iter()
        .any(|l| l.contains("Actions") && l.contains("boom_test")));
    assert!(lines
        .iter()
        .any(|l| l.contains("Rex config") && l.contains("generation 2")));

    rt_state.handle_key("j", None);
    assert!(detail_lines(&rt_state)
        .iter()
        .any(|l| l.contains("Runtime") && l.contains("Needs build")));

    // Stale runtime completions after refresh are ignored.
    let refresh = rt_state.handle_key("r", None);
    assert!(matches!(
        refresh.as_slice(),
        [Effect::StartQuery(_, JobRequest::List)]
    ));
    rt_state.on_job_event(JobEvent::Runtime(
        runtime_id,
        Snapshot::PendingReload {
            server: ServerMeta::default(),
        },
    ));
    assert!(detail_lines(&rt_state)
        .iter()
        .any(|l| l.contains("Runtime") && l.contains("Unknown")));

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
fn scoped_build_review_tracks_new_and_changed_pending_builds_across_refresh_and_restart() {
    let refresh_id = |effects: Vec<Effect>| {
        effects.into_iter().find_map(|effect| match effect {
            Effect::StartQuery(id, JobRequest::List) => Some(id),
            _ => None,
        }).expect("missing plugin list refresh")
    };
    let existing = |rev: &str| {
        let mut item = sample_plugin("existing", true, true, false);
        item.locked_rev = Some(rev.into());
        item
    };
    let mut state = ManagerState::new(false, false);
    let init = state.init(
        Viewport {
            width: 120,
            height: 24,
        },
        None,
    );
    let Effect::StartQuery(list_id, JobRequest::List) = init[0] else {
        panic!("expected initial list query")
    };
    state.on_job_event(JobEvent::Finished {
        job_id: list_id,
        result: Ok(JobOutcome::List(vec![existing("1111111111111111")])),
    });
    assert!(state.handle_key("w", None).is_empty());
    assert_eq!(state.status, "No new pending builds");

    state.handle_key("a", None);
    state.handle_key("", Some("github:example/added"));
    let plan_eff = state.handle_key("enter", None);
    let Effect::StartQuery(plan_id, JobRequest::PreviewAdd { .. }) = plan_eff[0] else {
        panic!("expected add plan")
    };
    state.on_job_event(JobEvent::Finished {
        job_id: plan_id,
        result: Ok(JobOutcome::AddPreview(Box::new(
            serde_json::from_value(serde_json::json!({
                "id": "added",
                "source": "github:example/added",
                "revision": "abc123",
                "adapter": "native",
                "recipe": null,
                "main": null,
                "entry": null,
                "init": null,
                "selection": "discovered",
                "requires_confirmation": false,
                "alternatives": [],
                "warnings": [],
                "plan_hash": "sha256:addplan"
            }))
            .unwrap(),
        ))),
    });
    let add_eff = state.handle_key("y", None);
    let Effect::StartWrite(add_id, JobRequest::Add { .. }) = add_eff[0] else {
        panic!("expected Add write")
    };
    let refresh = state.on_job_event(JobEvent::Finished {
        job_id: add_id,
        result: Ok(JobOutcome::Added {
            source: "github:example/added".into(),
            report: SyncReport {
                synced: vec!["existing".into(), "added".into()],
                skipped: Vec::new(),
                manifest_path: PathBuf::from("/tmp/manifest.lua"),
                reloaded: false,
                dry_run: false,
                planned: Vec::new(),
                pending_builds: vec!["existing".into(), "added".into()],
            },
        }),
    });
    let persisted = state.on_job_event(JobEvent::Finished {
        job_id: refresh_id(refresh),
        result: Ok(JobOutcome::List(vec![
            existing("1111111111111111"),
            sample_plugin("added", true, true, false),
        ])),
    });
    let Some(Effect::PersistState(saved)) = persisted.into_iter().next() else {
        panic!("expected persisted state")
    };
    assert_eq!(saved.build_review.as_deref(), Some("added"));

    let Node::Page { footer, status, .. } = state.render_view() else {
        panic!("expected page")
    };
    assert!(status.contains("1 pending build"), "{status}");
    assert!(footer.contains("w Review pending builds (1)"), "{footer}");
    assert!(footer.contains("B Review all"), "{footer}");

    let mut readonly = ManagerState::new(false, true);
    let ro_init = readonly.init(
        Viewport {
            width: 120,
            height: 24,
        },
        Some(saved.clone()),
    );
    let Effect::StartQuery(ro_list, JobRequest::List) = ro_init[0] else {
        panic!("expected list for readonly")
    };
    readonly.on_job_event(JobEvent::Finished {
        job_id: ro_list,
        result: Ok(JobOutcome::List(vec![
            existing("1111111111111111"),
            sample_plugin("added", true, true, false),
        ])),
    });
    assert!(matches!(
        readonly.handle_key("w", None).as_slice(),
        [Effect::StartQuery(_, JobRequest::BuildPlan { target_id: Some(target), force: false })]
            if target == "added"
    ));

    let mut restarted = ManagerState::new(false, false);
    let restart_init = restarted.init(
        Viewport {
            width: 120,
            height: 24,
        },
        Some(saved),
    );
    let Effect::StartQuery(restart_list, JobRequest::List) = restart_init[0] else {
        panic!("expected list after restart")
    };
    restarted.on_job_event(JobEvent::Finished {
        job_id: restart_list,
        result: Ok(JobOutcome::List(vec![
            existing("1111111111111111"),
            sample_plugin("added", true, true, false),
        ])),
    });

    let scoped_eff = restarted.handle_key("w", None);
    let Effect::StartQuery(plan_id, JobRequest::BuildPlan { target_id, force }) = &scoped_eff[0]
    else {
        panic!("expected scoped build plan")
    };
    assert_eq!(target_id.as_deref(), Some("added"));
    assert!(!force);

    restarted.on_job_event(JobEvent::Finished {
        job_id: *plan_id,
        result: Ok(JobOutcome::BuildPlan(BuildPlan {
            target: Some("added".into()),
            force: false,
            plan_hash: "sha256:added".into(),
            entries: vec![BuildPlanItem {
                id: "added".into(),
                rev: "abcdef12".into(),
                cmd: "sh build.sh".into(),
                steps: Vec::new(),
                source: "github:example/added".into(),
                cwd: PathBuf::from("/tmp/store/added"),
                data_dir: PathBuf::from("/tmp/data/added"),
                outputs: Vec::new(),
                requires_approval: true,
            }],
            skipped: Vec::new(),
        })),
    });
    assert!(restarted.handle_key("n", None).is_empty());
    assert_eq!(restarted.status, "Cancelled");

    let all_eff = restarted.handle_key("B", None);
    assert!(matches!(
        all_eff.as_slice(),
        [Effect::StartQuery(
            _,
            JobRequest::BuildPlan {
                target_id: None,
                force: false
            }
        )]
    ));

    let again_eff = restarted.handle_key("w", None);
    let Effect::StartQuery(plan_id2, JobRequest::BuildPlan { target_id, .. }) = &again_eff[1] else {
        panic!("expected scoped build plan retry after cancel")
    };
    assert_eq!(target_id.as_deref(), Some("added"));
    restarted.on_job_event(JobEvent::Finished {
        job_id: *plan_id2,
        result: Ok(JobOutcome::BuildPlan(BuildPlan {
            target: Some("added".into()),
            force: false,
            plan_hash: "sha256:added".into(),
            entries: vec![BuildPlanItem {
                id: "added".into(),
                rev: "abcdef12".into(),
                cmd: "sh build.sh".into(),
                steps: Vec::new(),
                source: "github:example/added".into(),
                cwd: PathBuf::from("/tmp/store/added"),
                data_dir: PathBuf::from("/tmp/data/added"),
                outputs: Vec::new(),
                requires_approval: true,
            }],
            skipped: Vec::new(),
        })),
    });
    let build_eff = restarted.handle_key("y", None);
    let Effect::StartWrite(build_id, JobRequest::Build { target_id, .. }) = &build_eff[0] else {
        panic!("expected scoped build write")
    };
    assert_eq!(target_id.as_deref(), Some("added"));

    let fail_refresh = restarted.on_job_event(JobEvent::Finished {
        job_id: *build_id,
        result: Err(JobFailure::Command {
            message: "runtime  build failed for 'added' (exit status: 7): sh build.sh\nboom".into(),
            rollback: None,
            post_commit: false,
        }),
    });
    restarted.on_job_event(JobEvent::Finished {
        job_id: refresh_id(fail_refresh),
        result: Ok(JobOutcome::List(vec![
            existing("1111111111111111"),
            sample_plugin("added", true, true, false),
        ])),
    });
    let Node::Page { hints, .. } = restarted.render_view() else {
        panic!("expected build log page")
    };
    assert!(hints.iter().any(|h| h.key == "w" && h.label == "Review retry"));

    let retry_eff = restarted.handle_key("w", None);
    let Effect::StartQuery(retry_plan, JobRequest::BuildPlan { target_id, .. }) = &retry_eff[0]
    else {
        panic!("expected retry build plan")
    };
    assert_eq!(target_id.as_deref(), Some("added"));
    restarted.on_job_event(JobEvent::Finished {
        job_id: *retry_plan,
        result: Ok(JobOutcome::BuildPlan(BuildPlan {
            target: Some("added".into()),
            force: false,
            plan_hash: "sha256:added2".into(),
            entries: vec![BuildPlanItem {
                id: "added".into(),
                rev: "abcdef12".into(),
                cmd: "sh build.sh".into(),
                steps: Vec::new(),
                source: "github:example/added".into(),
                cwd: PathBuf::from("/tmp/store/added"),
                data_dir: PathBuf::from("/tmp/data/added"),
                outputs: Vec::new(),
                requires_approval: true,
            }],
            skipped: Vec::new(),
        })),
    });
    let stale_list = restarted.handle_call("refresh", &serde_json::json!({}));
    restarted.on_job_event(JobEvent::Finished {
        job_id: refresh_id(stale_list),
        result: Ok(JobOutcome::List(vec![
            existing("1111111111111111"),
            sample_plugin("added", true, true, false),
        ])),
    });
    assert!(matches!(restarted.render_view(), Node::Page { body, .. } if matches!(*body, Node::Confirm { .. })));
    let ok_eff = restarted.handle_key("y", None);
    let Effect::StartWrite(ok_id, JobRequest::Build { .. }) = ok_eff[0] else {
        panic!("expected confirmed retry write")
    };
    let done_refresh = restarted.on_job_event(JobEvent::Finished {
        job_id: ok_id,
        result: Ok(JobOutcome::Build(BuildReport {
            built: vec![BuildEntry {
                id: "added".into(),
                cmd: "sh build.sh".into(),
                steps: Vec::new(),
                rev: "abcdef12".into(),
            }],
            skipped: Vec::new(),
            reloaded: false,
        })),
    });
    restarted.on_job_event(JobEvent::Finished {
        job_id: refresh_id(done_refresh),
        result: Ok(JobOutcome::List(vec![
            existing("1111111111111111"),
            sample_plugin("added", false, true, false),
        ])),
    });
    restarted.handle_key("esc", None);
    assert!(restarted.handle_key("w", None).is_empty());
    assert_eq!(restarted.status, "No new pending builds");

    let preview = restarted.handle_key("U", None);
    let [Effect::StartQuery(preview_id, JobRequest::PreviewUpdate { ids })] = preview.as_slice() else {
        panic!("expected update preview")
    };
    assert!(ids.is_empty());
    let plan = serde_json::from_value(serde_json::json!({
        "ids": [], "plan_hash": "approved", "skipped": {},
        "entries": [{
            "id":"existing", "source":"github:example/existing", "target":"branch:main",
            "old_head":"1111111111111111", "new_head":"2222222222222222", "resolved_version":"v2.0.0",
            "old_lock":{"id":"existing", "source":"github:example/existing", "adapter":"lua-file", "rev":"1111111111111111", "tree_hash":"tree"},
            "non_fast_forward":false, "commits":["feat: change"], "stat":"1 file changed"
        }]
    })).unwrap();
    restarted.on_job_event(JobEvent::Finished {
        job_id: *preview_id,
        result: Ok(JobOutcome::UpdatePreview(plan)),
    });
    let upd_eff = restarted.handle_key("y", None);
    let Effect::StartWrite(upd_id, JobRequest::ApplyUpdate { .. }) = upd_eff[0] else {
        panic!("expected update write")
    };
    let upd_refresh = restarted.on_job_event(JobEvent::Finished {
        job_id: upd_id,
        result: Ok(JobOutcome::Update(UpdateReport {
            updated: vec![UpdateEntry {
                id: "existing".into(),
                old_rev: "1111111111111111".into(),
                new_rev: "2222222222222222".into(),
                resolved_version: "v2.0.0".into(),
                changed: true,
                commits: vec!["feat: change".into()],
                needs_build: true,
            }],
            skipped_pinned: Vec::new(),
            reloaded: false,
            pending_builds: vec!["existing".into()],
        })),
    });
    restarted.on_job_event(JobEvent::Finished {
        job_id: refresh_id(upd_refresh),
        result: Ok(JobOutcome::List(vec![
            existing("2222222222222222"),
            sample_plugin("added", false, true, false),
        ])),
    });
    let changed_eff = restarted.handle_key("w", None);
    assert!(matches!(
        changed_eff.as_slice(),
        [Effect::StartQuery(
            _,
            JobRequest::BuildPlan {
                target_id: Some(target),
                force: false
            }
        )] if target == "existing"
    ));
}

#[test]
fn list_reconciliation_does_not_overwrite_open_confirm_or_non_list_page() {
    let mut state = ManagerState::new(false, false);
    state.resize(120, 24);
    state.plugins = vec![sample_plugin("alpha", true, true, false)];
    state.selected_id = Some("alpha".into());

    let sync_eff = state.handle_key("s", None);
    assert!(sync_eff.is_empty());
    let start = state.handle_key("y", None);
    let Effect::StartWrite(sync_id, JobRequest::Sync { .. }) = start[0] else {
        panic!("expected sync write")
    };
    let refresh = state.on_job_event(JobEvent::Finished {
        job_id: sync_id,
        result: Ok(JobOutcome::Sync(SyncReport {
            synced: vec!["alpha".into(), "beta".into()],
            skipped: Vec::new(),
            manifest_path: PathBuf::from("/tmp/manifest.lua"),
            reloaded: false,
            dry_run: false,
            planned: Vec::new(),
            pending_builds: vec!["alpha".into(), "beta".into()],
        })),
    });
    let Effect::StartQuery(refresh_id, JobRequest::List) = refresh[0] else {
        panic!("expected post-sync refresh")
    };

    state.handle_key("enter", None);
    state.on_job_event(JobEvent::Finished {
        job_id: refresh_id,
        result: Ok(JobOutcome::List(vec![
            sample_plugin("alpha", true, true, false),
            sample_plugin("beta", true, true, false),
        ])),
    });
    assert!(matches!(state.render_view(), Node::Page { body, .. } if matches!(*body, Node::KvList { .. })));

    let plan_eff = state.handle_key("w", None);
    let Effect::StartQuery(plan_id, JobRequest::BuildPlan { target_id, .. }) = &plan_eff[0] else {
        panic!("expected scoped plan from details")
    };
    assert_eq!(target_id.as_deref(), Some("beta"));
    state.on_job_event(JobEvent::Finished {
        job_id: *plan_id,
        result: Ok(JobOutcome::BuildPlan(BuildPlan {
            target: Some("beta".into()),
            force: false,
            plan_hash: "sha256:beta".into(),
            entries: vec![BuildPlanItem {
                id: "beta".into(),
                rev: "abcdef12".into(),
                cmd: "sh build.sh".into(),
                steps: Vec::new(),
                source: "github:example/beta".into(),
                cwd: PathBuf::from("/tmp/store/beta"),
                data_dir: PathBuf::from("/tmp/data/beta"),
                outputs: Vec::new(),
                requires_approval: true,
            }],
            skipped: Vec::new(),
        })),
    });
    assert!(matches!(state.render_view(), Node::Page { body, .. } if matches!(*body, Node::Confirm { .. })));
}

#[test]
fn update_check_distinguishes_no_updates_outdated_and_failure_with_last_success() {
    let mut state = ManagerState::new(false, false);
    state.resize(120, 24);
    state.plugins = vec![sample_plugin("alpha", false, true, false)];
    state.selected_id = Some("alpha".into());

    // Preloaded persisted record displays in footer before any new check
    state.set_last_update_check(UpdateCheckRecord {
        schema: 1,
        checked_at_unix: 1_700_000_000,
        outdated_count: 0,
        checked_count: 1,
    });
    let Node::Page { footer, .. } = state.render_view() else {
        panic!("missing page");
    };
    assert!(
        footer.contains("Checked 11-14 22:13Z · No updates"),
        "{footer}"
    );

    // Triggering outdated and receiving 0 outdated produces "No updates" + persist effect
    let effects = state.handle_key("o", None);
    let Effect::StartQuery(id_ok, JobRequest::Outdated) = effects[0] else {
        panic!("expected outdated query");
    };
    let done_effects = state.on_job_event(JobEvent::Finished {
        job_id: id_ok,
        result: Ok(JobOutcome::Outdated(vec![OutdatedEntry {
            id: "alpha".into(),
            source: "github:example/alpha".into(),
            current_version: Some("v1.2.3".into()),
            current_rev: Some("abcdef1234567890".into()),
            latest_version: Some("v1.2.3".into()),
            latest_rev: Some("abcdef1234567890".into()),
            outdated: false,
            pinned: false,
            dev: false,
            transitive: false,
            commits: Vec::new(),
        }])),
    });
    assert!(matches!(
        done_effects.as_slice(),
        [Effect::PersistUpdateCheck(rec)] if rec.outdated_count == 0 && rec.checked_count == 1
    ));
    assert!(state.status.starts_with("No updates ("), "{}", state.status);
    assert_eq!(state.status_tone, Tone::Ok);

    // A subsequent failure does NOT report "No updates"; it shows error + preserves last success
    let effects = state.handle_key("o", None);
    let Effect::StartQuery(id_err, JobRequest::Outdated) = effects[0] else {
        panic!("expected outdated query");
    };
    let fail_effects = state.on_job_event(JobEvent::Finished {
        job_id: id_err,
        result: Err(JobFailure::Command {
            message: "network unreachable".into(),
            rollback: None,
            post_commit: false,
        }),
    });
    assert!(fail_effects.is_empty());
    assert!(state.status.contains("Update check failed"), "{}", state.status);
    assert!(state.status.contains("network unreachable"), "{}", state.status);
    assert!(state.status.contains("last ok "), "{}", state.status);
    assert!(!state.status.contains("No updates"), "{}", state.status);
    assert_eq!(state.status_tone, Tone::Danger);

    let Node::Page { footer, .. } = state.render_view() else {
        panic!("missing page");
    };
    assert!(footer.contains("Check failed · last ok "), "{footer}");
}

#[test]
fn details_pane_renders_runtime_observability_fields() {
    let mut state = ManagerState::new(false, false);
    state.resize(120, 24);
    state.plugins = vec![sample_plugin("alpha", false, true, false)];
    state.selected_id = Some("alpha".into());
    state.set_observability(std::collections::BTreeMap::from([(
        "alpha".into(),
        RuntimeObservability {
            load_phase: Some("loaded".into()),
            load_ms: Some(12.4),
            timing_source: Some(TimingSource::RexMonotonic),
            actions: vec!["alpha_open".into(), "alpha_toggle".into()],
        },
    )]));

    let Node::Page { body, .. } = state.render_view() else {
        panic!("missing page");
    };
    let Node::Split { right, .. } = *body else {
        panic!("expected split");
    };
    let Node::KvList { lines, .. } = *right else {
        panic!("expected details kv_list");
    };
    let rendered: Vec<String> = lines
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|s| s.text.as_str())
                .collect::<String>()
        })
        .collect();
    assert!(
        rendered.iter().any(|l| l.contains("Load phase") && l.contains("loaded")),
        "{rendered:?}"
    );
    assert!(
        rendered
            .iter()
            .any(|l| l.contains("Load time") && l.contains("12 ms (monotonic)")),
        "{rendered:?}"
    );
    assert!(
        rendered
            .iter()
            .any(|l| l.contains("Actions") && l.contains("alpha_open, alpha_toggle")),
        "{rendered:?}"
    );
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
        adapter: AdapterKind::LuaFile,
        recipe_hash: None,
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
        [Effect::StartQuery(_, JobRequest::List), Effect::PersistState(_)]
    ));
    assert!(state.status.contains("restored alpha to 11111111"));
}

#[test]
fn multi_step_build_plan_reviews_all_steps_and_distinguishes_details() {
    let refresh_id = |effects: Vec<Effect>| {
        effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::StartQuery(id, JobRequest::List) => Some(id),
                _ => None,
            })
            .expect("missing plugin list refresh")
    };
    let mut state = ManagerState::new(false, false);
    let init = state.init(
        Viewport {
            width: 120,
            height: 24,
        },
        None,
    );
    let Effect::StartQuery(list_id, JobRequest::List) = init[0] else {
        panic!("expected list query");
    };
    let mut multi = sample_plugin("multi", true, true, false);
    multi.build_cmd = Some("[1/2] cargo build\n[2/2] npm ci".into());
    multi.build_steps = vec!["cargo build".into(), "npm ci".into()];
    state.on_job_event(JobEvent::Finished {
        job_id: list_id,
        result: Ok(JobOutcome::List(vec![multi])),
    });

    let Node::Page { body, .. } = state.render_view() else {
        panic!("expected Page");
    };
    let Node::Split { right, .. } = *body else {
        panic!("expected Split");
    };
    let Node::KvList { lines, .. } = *right else {
        panic!("expected KvList details");
    };
    let detail_text: Vec<String> = lines
        .iter()
        .map(|row| row.spans.iter().map(|s| s.text.as_str()).collect())
        .collect();
    assert!(
        detail_text.iter().any(|l| l.contains("Build 1/2") && l.contains("cargo build")),
        "{detail_text:?}"
    );
    assert!(
        detail_text.iter().any(|l| l.contains("Build 2/2") && l.contains("npm ci")),
        "{detail_text:?}"
    );

    state.resize(120, 10);
    let plan_eff = state.handle_key("b", None);
    let Effect::StartQuery(plan_id, JobRequest::BuildPlan { .. }) = plan_eff[0] else {
        panic!("expected BuildPlan query");
    };
    state.on_job_event(JobEvent::Finished {
        job_id: plan_id,
        result: Ok(JobOutcome::BuildPlan(BuildPlan {
            target: Some("multi".into()),
            force: false,
            plan_hash: "sha256:ordered".into(),
            entries: vec![BuildPlanItem {
                id: "multi".into(),
                rev: "abcdef12".into(),
                cmd: "[1/2] cargo build\n[2/2] npm ci".into(),
                steps: vec!["cargo build".into(), "npm ci".into()],
                source: "github:example/multi".into(),
                cwd: PathBuf::from("/tmp/store/multi"),
                data_dir: PathBuf::from("/tmp/data/multi"),
                outputs: Vec::new(),
                requires_approval: true,
            }],
            skipped: Vec::new(),
        })),
    });

    let mut seen = Vec::new();
    for _ in 0..10 {
        let Node::Page { body, hints, .. } = state.render_view() else {
            panic!("expected Page");
        };
        let Node::Confirm { lines, .. } = *body else {
            panic!("expected Confirm");
        };
        seen.extend(lines);
        if hints.iter().any(|h| h.key == "y") {
            break;
        }
        state.handle_key("j", None);
    }
    let joined = seen.join("\n");
    assert!(joined.contains("Step 1/2: $ cargo build"), "{joined}");
    assert!(joined.contains("Step 2/2: $ npm ci"), "{joined}");

    let build_eff = state.handle_key("y", None);
    let Effect::StartWrite(build_id, JobRequest::Build { plan_hash, .. }) = &build_eff[0] else {
        panic!("expected StartWrite(Build), got {build_eff:?}");
    };
    assert_eq!(plan_hash, "sha256:ordered");
    let after_build = state.on_job_event(JobEvent::Finished {
        job_id: *build_id,
        result: Ok(JobOutcome::Build(BuildReport {
            built: vec![BuildEntry {
                id: "multi".into(),
                cmd: "[1/2] cargo build\n[2/2] npm ci".into(),
                steps: vec!["cargo build".into(), "npm ci".into()],
                rev: "abcdef12".into(),
            }],
            skipped: Vec::new(),
            reloaded: false,
        })),
    });
    let list_after_build = refresh_id(after_build);
    let mut still_pending = sample_plugin("multi", true, true, false);
    still_pending.build_cmd = Some("[1/2] cargo build\n[2/2] npm ci".into());
    still_pending.build_steps = vec!["cargo build".into(), "npm ci".into()];
    state.on_job_event(JobEvent::Finished {
        job_id: list_after_build,
        result: Ok(JobOutcome::List(vec![still_pending])),
    });
    state.handle_key("esc", None);

    // Reconcile pending build review when step boundaries change even if naive newline join matches.
    assert!(state.handle_key("s", None).is_empty());
    let start_sync = state.handle_key("y", None);
    let Effect::StartWrite(sync_id, JobRequest::Sync { .. }) = start_sync[0] else {
        panic!("expected Sync");
    };
    let mut split_a = sample_plugin("multi", true, true, false);
    split_a.build_cmd = Some("[1/2] echo a\necho b\n[2/2] echo c".into());
    split_a.build_steps = vec!["echo a\necho b".into(), "echo c".into()];
    let mut split_b = sample_plugin("multi", true, true, false);
    split_b.build_cmd = Some("[1/2] echo a\n[2/2] echo b\necho c".into());
    split_b.build_steps = vec!["echo a".into(), "echo b\necho c".into()];

    let after_sync = state.on_job_event(JobEvent::Finished {
        job_id: sync_id,
        result: Ok(JobOutcome::Sync(SyncReport {
            synced: vec!["multi".into()],
            skipped: Vec::new(),
            manifest_path: PathBuf::from("/tmp/manifest.lua"),
            reloaded: false,
            dry_run: false,
            planned: Vec::new(),
            pending_builds: vec!["multi".into()],
        })),
    });
    let list_id2 = refresh_id(after_sync);
    state.on_job_event(JobEvent::Finished {
        job_id: list_id2,
        result: Ok(JobOutcome::List(vec![split_a])),
    });
    assert!(state.handle_key("s", None).is_empty());
    let start_sync2 = state.handle_key("y", None);
    let Effect::StartWrite(sync_id2, JobRequest::Sync { .. }) = start_sync2[0] else {
        panic!("expected second Sync");
    };
    let after_sync2 = state.on_job_event(JobEvent::Finished {
        job_id: sync_id2,
        result: Ok(JobOutcome::Sync(SyncReport {
            synced: vec!["multi".into()],
            skipped: Vec::new(),
            manifest_path: PathBuf::from("/tmp/manifest.lua"),
            reloaded: false,
            dry_run: false,
            planned: Vec::new(),
            pending_builds: vec!["multi".into()],
        })),
    });
    let list_id3 = refresh_id(after_sync2);
    let persisted = state.on_job_event(JobEvent::Finished {
        job_id: list_id3,
        result: Ok(JobOutcome::List(vec![split_b])),
    });
    let Some(Effect::PersistState(saved)) = persisted.into_iter().next() else {
        panic!("expected persisted state");
    };
    assert_eq!(saved.build_review.as_deref(), Some("multi"));
}
