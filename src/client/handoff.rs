//! "Take here": steal an agent from the active SSH machine to this machine's
//! local server (fork feature). The orchestration is the shared
//! `agent_handoff::steal`, run on a worker thread; progress and the outcome
//! come back to the client loop as `ClientLoopEvent::Handoff`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use super::ClientLoopEvent;

static EVENTS: OnceLock<tokio::sync::mpsc::Sender<ClientLoopEvent>> = OnceLock::new();
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
pub(crate) enum HandoffEvent {
    Progress {
        machine: String,
        step: String,
    },
    Done {
        machine: String,
        agent: String,
        tab_id: String,
    },
    Failed {
        machine: String,
        message: String,
    },
    /// Time to ask the local server for handoff conflicts.
    PollConflicts,
}

/// Ask for conflicts after each delay; the server's own wake check retries
/// for about 90 seconds while the network comes back.
pub(super) fn schedule_conflict_polls(delays: &'static [u64]) {
    let Some(events) = EVENTS.get().cloned() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("herdr-handoff-poll".into())
        .spawn(move || {
            let mut waited = 0;
            for &at in delays {
                std::thread::sleep(std::time::Duration::from_secs(at.saturating_sub(waited)));
                waited = at;
                if events
                    .blocking_send(ClientLoopEvent::Handoff(HandoffEvent::PollConflicts))
                    .is_err()
                {
                    return;
                }
            }
        });
}

pub(super) const AFTER_START: &[u64] = &[3];
pub(super) const AFTER_WAKE: &[u64] = &[15, 45, 100];

/// Enable "Take here" for this client; only a client running on the
/// destination machine (not an attached remote client) installs it.
pub(super) fn install(events: tokio::sync::mpsc::Sender<ClientLoopEvent>) {
    let _ = EVENTS.set(events);
}

pub(crate) fn available() -> bool {
    EVENTS.get().is_some()
}

/// Start taking `pane_id` from saved machine `profile_id`. Returns false when
/// unavailable or another take is already running.
pub(crate) fn start_steal(profile_id: String, machine: String, pane_id: String) -> bool {
    let Some(events) = EVENTS.get().cloned() else {
        return false;
    };
    if IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return false;
    }
    let spawned = std::thread::Builder::new()
        .name("herdr-take-here".into())
        .spawn(move || {
            let send = |event: HandoffEvent| {
                let _ = events.blocking_send(ClientLoopEvent::Handoff(event));
            };
            let options = crate::agent_handoff::steal::StealOptions {
                force: false,
                allow_dirty: false,
                overwrite_transcript: false,
                focus: true,
                sync_timeout: crate::agent_handoff::mirror::HandoffConfig::load().sync_timeout(),
            };
            let result = crate::agent_handoff::steal::steal(
                &crate::agent_handoff::steal::StealSource::Machine(profile_id),
                &pane_id,
                &crate::api::client::ApiClient::local(),
                &options,
                &mut |step| {
                    send(HandoffEvent::Progress {
                        machine: machine.clone(),
                        step: step.to_string(),
                    })
                },
            );
            IN_FLIGHT.store(false, Ordering::Release);
            send(match result {
                Ok(outcome) => HandoffEvent::Done {
                    machine,
                    agent: outcome.agent,
                    tab_id: outcome.tab_id,
                },
                Err(err) => HandoffEvent::Failed {
                    machine,
                    message: failure_message(&err),
                },
            });
        });
    if spawned.is_err() {
        IN_FLIGHT.store(false, Ordering::Release);
        return false;
    }
    true
}

fn failure_message(err: &crate::agent_handoff::steal::StealError) -> String {
    let tail = match err.step {
        "release" => " Files are applied here, but the agent may still be running there.",
        "launch" => " The session was ended there and its files are here; start the agent with its resume command.",
        _ => " The agent is still running there.",
    };
    format!("{}: {}.{tail}", err.step, err.message)
}
