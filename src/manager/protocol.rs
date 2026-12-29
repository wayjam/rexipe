use crate::commands::RuntimePaths;
use crate::manager::inspection::{load_update_check, save_update_check};
use crate::manager::jobs::JobDispatcher;
use crate::manager::state::{Effect, JobEvent, ManagerState, PersistedState, ViewMode, Viewport};
use crate::manager::view::Node;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, BufRead, Read, Write};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const VERSION: u16 = 1;
const MAX_INPUT_BYTES: usize = 64 * 1024;
const QUEUE_SIZE: usize = 64;
const BATCH_BUDGET: Duration = Duration::from_millis(4);
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientMsg {
    Init {
        version: u16,
        width: u16,
        height: u16,
        state: Option<PersistedState>,
    },
    Key {
        key: String,
        text: Option<String>,
        revision: Option<u64>,
    },
    Resize {
        width: u16,
        height: u16,
    },
    Call {
        method: String,
        #[serde(default)]
        args: Value,
    },
    Close,
}

#[derive(Debug, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServerMsg {
    Ready {
        version: u16,
    },
    Render {
        revision: u64,
        width: u16,
        height: u16,
        view: Node,
    },
    State {
        state: PersistedState,
    },
    Error {
        message: String,
    },
    Close,
}

enum LoopEvent {
    Client(ClientMsg),
    InputError(String),
    Job(JobEvent),
    Shutdown,
    Flushed,
    Disconnected,
}

fn read_input(mut input: impl BufRead, tx: SyncSender<LoopEvent>) {
    let mut line = Vec::new();
    loop {
        line.clear();
        let event = match input
            .by_ref()
            .take(MAX_INPUT_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
        {
            Err(err) => LoopEvent::InputError(err.to_string()),
            Ok(0) => LoopEvent::Client(ClientMsg::Close),
            Ok(n) if n > MAX_INPUT_BYTES => LoopEvent::InputError("Input exceeds 64 KiB".into()),
            Ok(_) if line.iter().all(u8::is_ascii_whitespace) => continue,
            Ok(_) => match serde_json::from_slice(&line) {
                Ok(msg) => LoopEvent::Client(msg),
                Err(err) => LoopEvent::InputError(format!("Invalid manager message: {err}")),
            },
        };
        let stop = matches!(
            event,
            LoopEvent::Client(ClientMsg::Close) | LoopEvent::InputError(_)
        );
        if tx.send(event).is_err() || stop {
            return;
        }
    }
}

fn write_msg(out: &mut impl Write, msg: &ServerMsg) -> io::Result<()> {
    serde_json::to_writer(&mut *out, msg).map_err(io::Error::other)?;
    out.write_all(b"\n")?;
    out.flush()
}

#[cfg(unix)]
fn output_disconnected() -> bool {
    let mut descriptor = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        events: 0,
        revents: 0,
    };
    // SAFETY: poll receives one live pollfd and returns without blocking.
    let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
    ready > 0 && descriptor.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

fn viewport(width: u16, height: u16) -> Result<Viewport, String> {
    if !(1..=512).contains(&width) || !(1..=256).contains(&height) {
        return Err("Expected a viewport between 1x1 and 512x256".into());
    }
    Ok(Viewport { width, height })
}

fn input_effects(
    state: &mut ManagerState,
    msg: ClientMsg,
    revision: u64,
) -> Result<Vec<Effect>, String> {
    Ok(match msg {
        ClientMsg::Init { .. } => return Err("Manager already initialized".into()),
        ClientMsg::Key {
            key,
            text,
            revision: drawn,
        } => {
            // A second page-down before the first page was drawn would count
            // invisible rows as reviewed. Only cancellation can skip a frame.
            if matches!(state.mode, ViewMode::Confirm(_))
                && (state.dirty || drawn != Some(revision))
                && !matches!(key.as_str(), "esc" | "escape" | "n" | "q" | "ctrl+c")
            {
                return Ok(Vec::new());
            }
            state.handle_key(&key, text.as_deref())
        }
        ClientMsg::Resize { width, height } => {
            viewport(width, height)?;
            state.resize(width, height);
            Vec::new()
        }
        ClientMsg::Call { method, args } => {
            let valid = match method.as_str() {
                "refresh" | "outdated" | "doctor" | "services" | "history" => {
                    args.is_null() || args.as_object().is_some_and(|a| a.is_empty())
                }
                "add" => args.as_object().is_some_and(|a| {
                    a.len() == 1
                        && a.get("source").and_then(|v| v.as_str()).is_some_and(|value| {
                            value.len() <= 4096
                                && !value.bytes().any(|b| b.is_ascii_control())
                                && !value.trim().is_empty()
                        })
                }),
                "select" | "filter" => {
                    let field = if method == "select" { "id" } else { "query" };
                    args.as_object().is_some_and(|a| a.len() == 1)
                        && args[field].as_str().is_some_and(|value| {
                            value.len() <= 4096
                                && !value.bytes().any(|b| b.is_ascii_control())
                                && (field != "id" || !value.trim_ascii().is_empty())
                        })
                }
                _ => false,
            };
            if !valid {
                return Err(format!("Invalid manager call: {method}"));
            }
            state.handle_call(&method, &args)
        }
        ClientMsg::Close => vec![Effect::Close],
    })
}

pub fn run_stdio(paths: &RuntimePaths) -> io::Result<()> {
    let (tx, rx) = mpsc::sync_channel(QUEUE_SIZE);
    let stdin_tx = tx.clone();
    thread::spawn(move || read_input(io::stdin().lock(), stdin_tx));

    let (viewport, persisted) = match rx.recv() {
        Ok(LoopEvent::Client(ClientMsg::Init {
            version: VERSION,
            width,
            height,
            state,
        })) => viewport(width, height).map(|vp| (vp, state)),
        Ok(LoopEvent::Client(ClientMsg::Close)) | Err(_) => return Ok(()),
        Ok(LoopEvent::InputError(message)) => Err(message),
        Ok(LoopEvent::Client(ClientMsg::Init { version, .. })) => Err(format!(
            "Worker protocol version mismatch: block sent v{version}, worker requires v{VERSION}. Run 'rexipe sync' to update."
        )),
        _ => Err(format!(
            "Expected manager init with protocol version {VERSION}"
        )),
    }
    .inspect_err(|message| {
        let _ = write_msg(
            &mut io::stdout().lock(),
            &ServerMsg::Error {
                message: message.clone(),
            },
        );
    })
    .map_err(io::Error::other)?;
    write_msg(
        &mut io::stdout().lock(),
        &ServerMsg::Ready { version: VERSION },
    )?;

    // Rex can terminate a block's command before its stdin reaches EOF.
    #[cfg(unix)]
    let shutdown = {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM])?;
        let handle = signals.handle();
        let signal_tx = tx.clone();
        thread::spawn(move || {
            if signals.forever().next().is_some() {
                let _ = signal_tx.send(LoopEvent::Shutdown);
            }
        });
        handle
    };

    // Only one frame can be in flight. While stdout is blocked, keep reducing events
    // and render the newest state once the writer acknowledges the previous frame.
    let (output, frames) = mpsc::sync_channel::<(Option<PersistedState>, ServerMsg)>(1);
    let (done, stopped) = mpsc::sync_channel(1);
    let writer_tx = tx.clone();
    thread::spawn(move || {
        let mut out = io::stdout().lock();
        loop {
            let (persist, msg) = match frames.recv_timeout(Duration::from_millis(250)) {
                Ok(frame) => frame,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // A query may hold a lock without producing another frame.
                    #[cfg(unix)]
                    if output_disconnected() {
                        let _ = writer_tx.send(LoopEvent::Disconnected);
                        break;
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let result = persist
                .map_or(Ok(()), |state| {
                    write_msg(&mut out, &ServerMsg::State { state })
                })
                .and_then(|_| write_msg(&mut out, &msg));
            if result.is_err() {
                let _ = writer_tx.send(LoopEvent::Disconnected);
                break;
            }
            if !matches!(msg, ServerMsg::Render { .. }) {
                break;
            }
            let _ = writer_tx.send(LoopEvent::Flushed);
        }
        let _ = done.send(());
    });

    let (job_tx, job_rx) = mpsc::sync_channel(QUEUE_SIZE);
    thread::spawn(move || {
        for event in job_rx {
            if tx.send(LoopEvent::Job(event)).is_err() {
                break;
            }
        }
    });
    let dispatcher = JobDispatcher::new(paths.clone(), job_tx);
    let mut state = ManagerState::new(paths.config_readonly(), paths.lockfile_readonly());
    if let Some(record) = load_update_check(&paths.data_dir) {
        state.set_last_update_check(record);
    }
    let mut pending = None;
    let mut revision = 0;
    let mut writing = false;
    let mut next_frame = Instant::now();
    let mut effects = state.init(viewport, persisted);
    let last = 'session: loop {
        let start = Instant::now();
        for index in 0..QUEUE_SIZE {
            for effect in effects.drain(..) {
                match effect {
                    Effect::StartQuery(id, req) => dispatcher.start_query(id, req),
                    Effect::ReadRuntime(id) => dispatcher.read_runtime(id),
                    Effect::StartWrite(id, req) => dispatcher.start_write(id, req),
                    Effect::CancelQuery(id) => dispatcher.cancel_query(id),
                    Effect::PersistState(p) => pending = Some(p),
                    Effect::PersistUpdateCheck(record) => {
                        let _ = save_update_check(&paths.data_dir, &record);
                    }
                    Effect::Close => break 'session ServerMsg::Close,
                }
            }
            let render = !writing && (state.dirty || pending.is_some());
            if index + 1 == QUEUE_SIZE
                || start.elapsed() >= BATCH_BUDGET
                || (render && Instant::now() >= next_frame)
            {
                break;
            }
            let event = if render {
                let deadline = next_frame.min(start + BATCH_BUDGET);
                match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(event) => event,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break 'session ServerMsg::Close,
                }
            } else {
                let Ok(event) = rx.recv() else {
                    break 'session ServerMsg::Close;
                };
                event
            };
            effects = match event {
                LoopEvent::Client(msg) => match input_effects(&mut state, msg, revision) {
                    Ok(effects) => effects,
                    Err(message) => break 'session ServerMsg::Error { message },
                },
                LoopEvent::InputError(message) => break 'session ServerMsg::Error { message },
                LoopEvent::Job(event) => state.on_job_event(event),
                LoopEvent::Flushed => {
                    writing = false;
                    Vec::new()
                }
                LoopEvent::Shutdown => {
                    break 'session ServerMsg::Error {
                        message: "Worker was stopped by Rex".into(),
                    }
                }
                LoopEvent::Disconnected => break 'session ServerMsg::Close,
            };
        }
        if writing || (!state.dirty && pending.is_none()) || Instant::now() < next_frame {
            continue;
        }
        revision += 1;
        let msg = ServerMsg::Render {
            revision,
            width: state.viewport.width,
            height: state.viewport.height,
            view: state.render_view(),
        };
        if output.send((pending.take(), msg)).is_err() {
            break 'session ServerMsg::Close;
        }
        state.dirty = false;
        writing = true;
        next_frame = Instant::now() + FRAME_INTERVAL;
    };
    drop(rx);
    drop(dispatcher);
    #[cfg(unix)]
    shutdown.close();
    let _ = output.send((pending, last));
    let _ = stopped.recv_timeout(Duration::from_millis(250));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::state::JobRequest;

    #[test]
    fn init_rejects_version_mismatch_with_diagnostic_message() {
        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(LoopEvent::Client(ClientMsg::Init {
            version: 999,
            width: 120,
            height: 24,
            state: None,
        }))
        .unwrap();

        let err = match rx.recv() {
            Ok(LoopEvent::Client(ClientMsg::Init { version: VERSION, .. })) => panic!("unexpected match"),
            Ok(LoopEvent::Client(ClientMsg::Init { version, .. })) => format!(
                "Worker protocol version mismatch: block sent v{version}, worker requires v{VERSION}. Run 'rexipe sync' to update."
            ),
            _ => panic!("unexpected event"),
        };
        assert!(err.contains("Worker protocol version mismatch"));
        assert!(err.contains("block sent v999"));
        assert!(err.contains("requires v1"));
    }

    #[test]
    fn only_the_drawn_confirmation_can_approve_a_write() {
        let mut state = ManagerState::new(false, false);
        let approve = |revision| ClientMsg::Key {
            key: "y".into(),
            text: None,
            revision,
        };
        state.handle_key("s", None);
        assert!(input_effects(&mut state, approve(Some(1)), 1)
            .unwrap()
            .is_empty());
        state.dirty = false;
        assert!(input_effects(&mut state, approve(None), 2)
            .unwrap()
            .is_empty());
        assert!(input_effects(&mut state, approve(Some(1)), 2)
            .unwrap()
            .is_empty());
        state.resize(80, 24);
        assert!(input_effects(&mut state, approve(Some(2)), 2)
            .unwrap()
            .is_empty());
        state.dirty = false;
        assert!(matches!(
            input_effects(&mut state, approve(Some(3)), 3)
                .unwrap()
                .as_slice(),
            [Effect::StartWrite(_, JobRequest::Sync { .. })]
        ));
    }

    #[test]
    fn returning_from_patch_diff_keeps_confirm_redraw_gate_active() {
        use crate::manager::state::{JobEvent, JobOutcome};

        let mut state = ManagerState::new(false, false);
        state.resize(120, 24);
        let from = "a".repeat(40);
        let to = "b".repeat(40);
        let plan = serde_json::from_value(serde_json::json!({
            "ids": ["alpha"],
            "plan_hash": "sha256:gate",
            "skipped": {},
            "entries": [{
                "id": "alpha",
                "source": "github:example/alpha",
                "target": "branch:main",
                "old_head": from,
                "new_head": to,
                "resolved_version": "main",
                "old_lock": {
                    "id": "alpha",
                    "source": "github:example/alpha",
                    "adapter": "lua-file",
                    "rev": from,
                    "tree_hash": "t1"
                },
                "non_fast_forward": false,
                "commits": ["bbbbbbb fix"],
                "stat": "1 file changed"
            }]
        }))
        .unwrap();
        let effects = state.handle_key("r", None);
        let Effect::StartQuery(job_id, _) = effects[0] else {
            panic!("expected query");
        };
        state.on_job_event(JobEvent::Finished {
            job_id,
            result: Ok(JobOutcome::UpdatePreview(plan)),
        });
        state.dirty = false;

        // Open diff on drawn revision 1, then press Esc -> returns to Confirm with dirty=true.
        assert!(matches!(
            input_effects(
                &mut state,
                ClientMsg::Key {
                    key: "d".into(),
                    text: None,
                    revision: Some(1),
                },
                1,
            )
            .unwrap()
            .as_slice(),
            [Effect::StartQuery(_, JobRequest::UpdateDiff { .. })]
        ));
        state.dirty = false;
        let _ = input_effects(
            &mut state,
            ClientMsg::Key {
                key: "esc".into(),
                text: None,
                revision: Some(2),
            },
            2,
        )
        .unwrap();
        assert!(matches!(state.mode, ViewMode::Confirm(_)));
        assert!(state.dirty);

        // Approval before redraw must be dropped by the SDUI revision/dirty gate.
        let approve = |rev| ClientMsg::Key {
            key: "y".into(),
            text: None,
            revision: rev,
        };
        assert!(input_effects(&mut state, approve(Some(2)), 2)
            .unwrap()
            .is_empty());
        state.dirty = false;
        assert!(input_effects(&mut state, approve(Some(2)), 3)
            .unwrap()
            .is_empty());
        assert!(matches!(
            input_effects(&mut state, approve(Some(3)), 3)
                .unwrap()
                .as_slice(),
            [Effect::StartWrite(_, JobRequest::ApplyUpdate { plan_hash, .. })]
                if plan_hash == "sha256:gate"
        ));
    }
}
