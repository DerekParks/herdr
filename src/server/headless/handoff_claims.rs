//! Fork: check the handoff mirror for sessions picked up elsewhere.

use super::*;

impl HeadlessServer {
    /// `agent.handoff.mirror_list` / `agent.handoff.pickup`: network and git
    /// work happens on a worker; a pickup comes back to launch on the loop.
    pub(super) fn start_mirror_request(
        &mut self,
        request: api::schema::Request,
        respond_to: std::sync::mpsc::Sender<String>,
    ) {
        let Some(remote) = crate::agent_handoff::mirror::HandoffConfig::load().remote else {
            let _ = respond_to.send(crate::app::encode_api_error(
                request.id,
                "mirror_not_configured",
                format!(
                    "no handoff mirror configured; set `remote` in {}",
                    crate::agent_handoff::mirror::HandoffConfig::path().display()
                ),
            ));
            return;
        };
        let id = request.id;
        let events = self.server_event_tx.clone();
        let job: Box<dyn FnOnce() + Send> = match request.method {
            api::schema::Method::AgentHandoffMirrorList(_) => {
                let roots = self.app.open_repo_roots();
                Box::new(move || {
                    let response = match crate::app::list_mirror(&remote, &roots) {
                        Ok(entries) => crate::app::encode_api_success(
                            id,
                            api::schema::ResponseResult::AgentHandoffMirror { entries },
                        ),
                        Err(err) => crate::app::encode_api_error(id, "mirror_unreachable", err),
                    };
                    let _ = respond_to.send(response);
                })
            }
            api::schema::Method::AgentHandoffPickup(params) => Box::new(move || {
                match crate::app::import_from_mirror(
                    &remote,
                    std::path::Path::new(&params.repo_root),
                    &params.key,
                ) {
                    Ok(import) => {
                        let _ = events.blocking_send(ServerEvent::HandoffPickupImported {
                            id,
                            respond_to,
                            import: Box::new(import),
                            focus: params.focus,
                        });
                    }
                    Err((code, message)) => {
                        let _ = respond_to.send(crate::app::encode_api_error(id, code, message));
                    }
                }
            }),
            _ => return,
        };
        if let Err(err) = std::thread::Builder::new()
            .name("herdr-handoff-mirror".into())
            .spawn(job)
        {
            tracing::warn!(err = %err, "failed to spawn handoff mirror request");
        }
    }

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
