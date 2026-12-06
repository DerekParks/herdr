//! Fork: check the handoff mirror for sessions picked up elsewhere.

use super::*;

impl HeadlessServer {
    /// Fetch claims off the server loop, retrying while the network comes
    /// back after a wake; answers `reply` (an `agent.handoff.conflicts`
    /// request) when given.
    pub(super) fn start_claim_check(
        &mut self,
        reply: Option<(String, std::sync::mpsc::Sender<String>)>,
        attempts: u32,
    ) {
        let remote = crate::agent_handoff::mirror::HandoffConfig::load().remote;
        let targets = self.app.claim_check_targets();
        let Some(remote) = remote.filter(|_| !targets.is_empty()) else {
            if let Some((id, respond_to)) = reply {
                let _ = respond_to.send(self.app.handoff_conflicts_response(id));
            }
            return;
        };
        let events = self.server_event_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("herdr-handoff-claims".into())
            .spawn(move || {
                let mut last_error = String::new();
                for attempt in 0..attempts.max(1) {
                    if attempt > 0 {
                        std::thread::sleep(std::time::Duration::from_secs(10));
                    }
                    match crate::app::check_claims(&remote, &targets) {
                        Ok(found) => {
                            let _ =
                                events.blocking_send(ServerEvent::HandoffClaims { found, reply });
                            return;
                        }
                        Err(err) => last_error = err,
                    }
                }
                tracing::info!(err = %last_error, "handoff mirror unreachable; claims not checked");
                if let Some((id, respond_to)) = reply {
                    let _ = respond_to.send(crate::app::encode_api_error(
                        id,
                        "mirror_unreachable",
                        last_error,
                    ));
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(err = %err, "failed to spawn handoff claim check");
        }
    }
}
