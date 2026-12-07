//! Wake-after-stolen detection (fork feature).
//!
//! When another machine picks up a mirrored checkpoint, it records a claim.
//! A session still running here whose checkpoint was claimed elsewhere is a
//! conflict: both copies would diverge. Nothing prevents that outright; the
//! server freezes the local agent and asks the user to end it here or keep
//! both. A kept claim is remembered so it is not raised again.

use std::collections::HashSet;

use crate::terminal::TerminalId;

use super::mirror::{Claim, FoundClaim};

#[derive(Debug, Clone)]
pub(crate) struct PendingConflict {
    pub key: String,
    pub terminal_id: TerminalId,
    pub claim_commit: String,
    pub claim: Claim,
    /// The frozen process group, to continue on resolution.
    pub frozen_pgid: Option<u32>,
    /// The session identity at freeze time. An agent that suspends itself
    /// hands the pane back to its shell, which reads as the agent exiting;
    /// `keep` restores the identity.
    pub session: Option<crate::api::schema::AgentSessionInfo>,
}

#[derive(Debug, Default)]
pub(crate) struct HandoffConflicts {
    pending: Vec<PendingConflict>,
    acked: HashSet<String>,
}

impl HandoffConflicts {
    /// Conflicts among `claims` for live `(key, terminal)` sessions on
    /// machine `me` that are neither pending nor kept already.
    pub(crate) fn detect(
        &self,
        live: &[(String, TerminalId)],
        claims: &[FoundClaim],
        me: &str,
    ) -> Vec<PendingConflict> {
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        claims
            .iter()
            .filter(|(_, commit, claim)| {
                !self.acked.contains(commit)
                    && !same(&claim.machine, me)
                    && claim
                        .from_machine
                        .as_deref()
                        .is_some_and(|from| same(from, me))
            })
            .filter_map(|(key, commit, claim)| {
                let (_, terminal_id) = live.iter().find(|(live_key, _)| live_key == key)?;
                let already = self.pending.iter().any(|p| &p.claim_commit == commit);
                (!already).then(|| PendingConflict {
                    key: key.clone(),
                    terminal_id: terminal_id.clone(),
                    claim_commit: commit.clone(),
                    claim: claim.clone(),
                    frozen_pgid: None,
                    session: None,
                })
            })
            .collect()
    }

    pub(crate) fn add(&mut self, conflict: PendingConflict) {
        self.pending.push(conflict);
    }

    pub(crate) fn pending(&self) -> &[PendingConflict] {
        &self.pending
    }

    /// Remove and return the conflict for `key`; when `keep`, its claim is
    /// remembered so it is not raised again.
    pub(crate) fn take(&mut self, key: &str, keep: bool) -> Option<PendingConflict> {
        let index = self.pending.iter().position(|p| p.key == key)?;
        let conflict = self.pending.remove(index);
        if keep {
            self.acked.insert(conflict.claim_commit.clone());
        }
        Some(conflict)
    }

    /// Drop conflicts whose terminal no longer exists.
    pub(crate) fn is_pending_terminal(&self, terminal_id: &TerminalId) -> bool {
        self.pending.iter().any(|p| &p.terminal_id == terminal_id)
    }

    pub(crate) fn retain_terminals(&mut self, exists: impl Fn(&TerminalId) -> bool) {
        self.pending.retain(|p| exists(&p.terminal_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(machine: &str, from: &str) -> Claim {
        Claim {
            machine: machine.into(),
            from_machine: Some(from.into()),
            from_generation: 1,
            taken_at_ms: 2,
        }
    }

    #[test]
    fn only_live_sessions_claimed_from_here_by_others_conflict() {
        let conflicts = HandoffConflicts::default();
        let t1 = TerminalId::alloc();
        let live = vec![("claude-a".to_string(), t1.clone())];
        let claims = vec![
            ("claude-a".into(), "c1".into(), claim("laptop", "Desktop")),
            ("claude-a".into(), "c2".into(), claim("desktop", "desktop")),
            ("claude-a".into(), "c3".into(), claim("laptop", "homelab")),
            ("claude-z".into(), "c4".into(), claim("laptop", "desktop")),
        ];
        let found = conflicts.detect(&live, &claims, "desktop");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].claim_commit, "c1");
        assert_eq!(found[0].terminal_id, t1);
    }

    #[test]
    fn pending_and_kept_claims_are_not_raised_again() {
        let mut conflicts = HandoffConflicts::default();
        let live = vec![("claude-a".to_string(), TerminalId::alloc())];
        let claims = vec![("claude-a".into(), "c1".into(), claim("laptop", "desktop"))];
        for found in conflicts.detect(&live, &claims, "desktop") {
            conflicts.add(found);
        }
        assert!(conflicts.detect(&live, &claims, "desktop").is_empty());
        assert!(conflicts.take("claude-a", true).is_some());
        assert!(conflicts.pending().is_empty());
        assert!(conflicts.detect(&live, &claims, "desktop").is_empty());

        let newer = vec![("claude-a".into(), "c9".into(), claim("laptop", "desktop"))];
        assert_eq!(conflicts.detect(&live, &newer, "desktop").len(), 1);
        for found in conflicts.detect(&live, &newer, "desktop") {
            conflicts.add(found);
        }
        assert!(conflicts.take("claude-a", false).is_some());
        assert_eq!(conflicts.detect(&live, &newer, "desktop").len(), 1);
    }
}
