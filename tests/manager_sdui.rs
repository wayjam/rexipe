use rexipe::commands::{BuildPlan, BuildPlanItem, OutdatedEntry, PluginListItem};
use rexipe::manager::runtime::{BindingConflict, LoadState, RuntimeInfo, ServerMeta, Snapshot};
use rexipe::manager::state::{
    Effect, FilterKind, JobEvent, JobFailure, JobOutcome, JobRequest, ManagerState, PersistedState,
    Viewport,
};
use rexipe::manager::view::{
    display_width, parse_ansi_spans, truncate_cells, Node, StyledSpan, Tone,
};
use rexipe::progress::ProgressEvent;
use std::path::PathBuf;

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
            "old_lock":{"id":"alpha", "source":"github:example/alpha", "adapter":"raw", "rev":"a".repeat(40), "tree_hash":"tree"},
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
